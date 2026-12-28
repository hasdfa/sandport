use super::*;
use axum::body::to_bytes;
use std::os::unix::fs::symlink;

fn fixture() -> (tempfile::TempDir, Volumes) {
    let dir = tempfile::tempdir().unwrap();
    let store = Volumes {
        dir: dir.path().to_path_buf(),
        locks: Arc::default(),
        transfers: Arc::new(Semaphore::new(16)),
        quota: 0,
    };
    (dir, store)
}

fn request(method: &str, suffix: &str, data: impl Into<Body>) -> Request {
    Request::builder()
        .method(method)
        .uri(format!("/v1/volumes/demo{suffix}"))
        .body(data.into())
        .unwrap()
}

async fn call(store: &Volumes, req: Request, status: u16) -> String {
    let response = store.handle(req, false).await.into_response();
    let got = response.status();
    let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
    let body = String::from_utf8(bytes.to_vec()).unwrap();
    assert_eq!(got, status, "{body}");
    body
}

#[tokio::test]
async fn files_are_atomic_paginated_and_range_readable() {
    let (_temp, store) = fixture();
    let data = call(&store, request("PUT", "", r#"{"sync_mode":"git"}"#), 201).await;
    let reopened = call(&store, request("PUT", "", ""), 200).await;
    assert_eq!(data, reopened);
    call(
        &store,
        request("POST", "/files/folder", r#"{"path":"/docs"}"#),
        201,
    )
    .await;
    let note = "/files/content?path=/docs/note";
    call(&store, request("PUT", note, "hello"), 201).await;
    call(&store, request("PUT", note, "clobber"), 409).await;
    let mut req = request("PUT", &format!("{note}&overwrite=true"), "another");
    req.headers_mut()
        .insert(header::CONTENT_LENGTH, (FILE_LIMIT + 1).into());
    call(&store, req, 413).await;
    let mut streamed = request("PUT", &format!("{note}&overwrite=true"), "");
    *streamed.body_mut() = Body::from(vec![0_u8; FILE_LIMIT as usize + 1]);
    call(&store, streamed, 413).await;
    assert_eq!(call(&store, request("GET", note, ""), 200).await, "hello");
    call(
        &store,
        request("PUT", &format!("{note}&overwrite=true"), "bye"),
        201,
    )
    .await;
    for (range, status, expected) in [
        ("bytes=1-2", 206, "ye"),
        ("bytes=-1", 206, "e"),
        ("bytes=3-", 416, ""),
    ] {
        let mut req = request("GET", note, "");
        req.headers_mut()
            .insert(header::RANGE, range.parse().unwrap());
        assert_eq!(call(&store, req, status).await, expected);
    }
    let page = "/files?recursive=true&limit=1";
    let first = call(&store, request("GET", page, ""), 200).await;
    assert_eq!(
        serde_json::from_str::<Value>(&first).unwrap()["next_cursor"],
        "/docs"
    );
    let next = call(
        &store,
        request("GET", &format!("{page}&cursor=/docs"), ""),
        200,
    )
    .await;
    let next: Value = serde_json::from_str(&next).unwrap();
    assert_eq!(next["entries"][0]["path"], "/docs/note");
    assert!(next["next_cursor"].is_null());
    assert_eq!(
        store
            .handle(request("DELETE", "", ""), true)
            .await
            .into_response()
            .status(),
        409
    );
    call(
        &store,
        request("DELETE", "/files?path=/docs&recursive=true", ""),
        200,
    )
    .await;
    call(&store, request("GET", note, ""), 404).await;
    call(&store, request("DELETE", "", ""), 204).await;
    call(&store, request("DELETE", "?missing_ok=true", ""), 204).await;
}

#[test]
fn cursor_resumes_after_nested_files_and_across_siblings() {
    let (_temp, store) = fixture();
    let volume = store.create("demo", false).unwrap();
    fs::create_dir(volume.root.join("dir")).unwrap();
    for path in ["x", "z", "a", "b", "dir/b", "dir/a", "dir/c"] {
        fs::write(volume.root.join(path), []).unwrap();
    }
    let mut query = HashMap::from([("limit".to_string(), "2".to_string())]);
    let mut names = vec![];
    for _ in 0..4 {
        let result = listing(File::open(&volume.root).unwrap(), "/", &query, true).unwrap();
        for entry in result["entries"].as_array().unwrap() {
            names.push(entry["path"].as_str().unwrap().to_owned());
        }
        let Some(cursor) = result["next_cursor"].as_str() else {
            break;
        };
        query.insert("cursor".into(), cursor.into());
    }
    assert_eq!(
        names,
        ["/a", "/b", "/dir", "/dir/a", "/dir/b", "/dir/c", "/x", "/z"]
    );
}

#[tokio::test]
async fn guest_paths_do_not_follow_links_or_inject_mount_options() {
    let (temp, store) = fixture();
    let volume = store.create("demo", false).unwrap();
    let private = temp.path().join("outside");
    fs::write(&private, "private").unwrap();
    symlink(temp.path(), volume.root.join("external")).unwrap();
    symlink(&private, volume.root.join("link")).unwrap();
    for path in ["/../outside", "/external/outside", "/link"] {
        call(
            &store,
            request("GET", &format!("/files/content?path={path}"), ""),
            400,
        )
        .await;
    }
    call(
        &store,
        request("PUT", "/files/content?path=/external/foo", "bad"),
        400,
    )
    .await;
    assert!(!temp.path().join("foo").exists());
    call(
        &store,
        request("PUT", "/files/content?path=/link&overwrite=true", "safe"),
        201,
    )
    .await;
    assert_eq!(fs::read_to_string(private).unwrap(), "private");
    call(
        &store,
        request("DELETE", "/files?path=/&recursive=true", ""),
        400,
    )
    .await;
    for bad in [
        "/../outside",
        "/external",
        "/external/sub",
        "/bad,volume-opt=device=/home",
    ] {
        let req = serde_json::from_value(json!({"/drive":{"volume":"demo","subdir":bad}})).unwrap();
        assert!(store.mounts(&req).await.is_err());
    }
    let req = serde_json::from_value(json!({
        "/drive":{"volume":"demo", "subdir":"/user/me", "read_only":true, "share":"node"},
        "/other":{"volume":"missing","required":false}
    }))
    .unwrap();
    let mounts = store.mounts(&req).await.unwrap();
    assert_eq!(mounts.mounts.len(), 1);
    assert_eq!(mounts.failures[0]["code"], "volume_not_found");
    assert!(mounts.args[1].ends_with("volume-subpath=user/me,readonly"));
}

async fn json_call(store: &Volumes, req: Request, status: u16) -> Value {
    serde_json::from_str(&call(store, req, status).await).unwrap()
}

#[tokio::test]
async fn inventory_pages_unmounted_volumes_without_scanning_guest_files() {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
    let (dir, store) = fixture();
    let list = |q: &str| {
        Request::get(format!("/v1/volumes{q}"))
            .body(Body::empty())
            .unwrap()
    };
    assert_eq!(
        json_call(&store, list(""), 200).await,
        json!({"volumes":[],"next_cursor":null})
    );
    let drive = store.create("project", false).unwrap();
    let workspace = store.create("account", true).unwrap();
    // A usage walk would reject this filename.
    fs::write(drive.root.join(OsStr::from_bytes(b"\xff")), []).unwrap();
    symlink(drive.parent(), dir.path().join("link")).unwrap();
    fs::create_dir(dir.path().join("empty")).unwrap();
    let _staged = tempfile::tempdir_in(dir.path()).unwrap();
    let first = json_call(&store, list("?limit=1"), 200).await;
    assert_eq!(
        first["volumes"],
        json!([workspace.summary("account").unwrap()])
    );
    assert_eq!(first["next_cursor"], "account");
    let next = json_call(&store, list("?limit=1&before=account"), 200).await;
    assert_eq!(next["volumes"][0]["id"], drive.id);
    assert_eq!(next["volumes"][0]["type"], "sharedfs");
    assert!(next["volumes"][0].get("usage").is_none());
    assert!(next["next_cursor"].is_null());
    let page = json_call(&store, list("?paginated=true&limit=1&offset=1"), 200).await;
    assert_eq!(
        page,
        json!({"rows":next["volumes"],"offset":1,"limit":1,"total":2,"has_more":false})
    );
    let page = json_call(&store, list("?paginated=true&limit=1"), 200).await;
    assert_eq!(page["has_more"], true);
    assert_eq!(page["rows"][0]["type"], "block");
    for q in [
        "?limit=0",
        "?limit=201",
        "?offset=-1",
        "?before=../bad",
        "?before=account&paginated=true",
    ] {
        call(&store, list(q), 400).await;
    }
}

#[tokio::test]
async fn named_block_workspace_and_legacy_drives_reopen_with_their_mount_type() {
    let (_temp, store) = fixture();
    let create = || {
        Request::builder()
            .method("POST")
            .uri("/v1/volumes")
            .body(Body::from(r#"{"name":"demo","type":"block"}"#))
            .unwrap()
    };
    let volume = json_call(&store, create(), 201).await;
    assert_eq!(volume["type"], "block");
    call(&store, create(), 409).await;
    let reopened = json_call(&store, request("PUT", "", r#"{"sync_mode":"git"}"#), 200).await;
    assert_eq!(volume["id"], reopened["id"]);
    call(&store, request("PUT", "", r#"{"type":"sharedfs"}"#), 409).await;
    let mounts = |share: &str| {
        serde_json::from_value(json!({"/workspace":{"volume":"demo","share":share}})).unwrap()
    };
    assert!(store.mounts(&mounts("private")).await.is_ok());
    assert!(store.mounts(&mounts("node")).await.is_err());
    call(&store, request("DELETE", "", ""), 204).await;
    let drive = json_call(&store, request("PUT", "", r#"{"sync_mode":"drive"}"#), 201).await;
    assert_ne!(drive["id"], volume["id"]);
    assert_eq!(drive["type"], "sharedfs");
    assert!(store.mounts(&mounts("node")).await.is_ok());
}

#[tokio::test]
async fn conditional_writes_have_one_winner_and_history_is_immutable() {
    let (_temp, store) = fixture();
    let v = store.create("demo", false).unwrap();
    let url = "/files/content?path=/work/file";
    let first = json_call(
        &store,
        request(
            "PUT",
            &format!("{url}&mode=640&mtime_ms=1700000000000"),
            "before",
        ),
        201,
    )
    .await;
    let read = store.handle(request("GET", url, ""), false).await.unwrap();
    let etag = read.headers()[header::ETAG].clone();
    assert_eq!(etag.to_str().unwrap(), format!("{}", first["version"]));
    let stat = json_call(
        &store,
        request("GET", "/files/stat?path=/work/file", ""),
        200,
    )
    .await;
    assert_eq!(stat["version"], first["version"]);
    assert_eq!(stat["mtime"], 1700000000000u64);
    assert_eq!(stat["mode"], 0o640);
    let save = |data| {
        let mut req = request("PUT", &format!("{url}&overwrite=true"), data);
        req.headers_mut().insert(header::IF_MATCH, etag.clone());
        store.handle(req, false)
    };
    let (a, b) = tokio::join!(save("one"), save("two"));
    let mut status = [
        a.into_response().status().as_u16(),
        b.into_response().status().as_u16(),
    ];
    status.sort();
    assert_eq!(status, [201, 412]);
    let old = first["commit_id"].as_str().unwrap();
    fs::write(v.root.join("work/file"), "guest edit").unwrap();
    assert_eq!(
        call(&store, request("GET", &format!("{url}&at={old}"), ""), 200).await,
        "before"
    );
    let usage = json_call(&store, request("GET", "/files/usage?path=/work", ""), 200).await;
    assert_eq!(usage["bytes"], 10);
    assert_eq!(usage["files"], 1);
    let restore = || request("POST", "/restore", json!({"to":old}).to_string());
    assert_eq!(
        store.handle(restore(), true).await.into_response().status(),
        409
    );
    let restored = json_call(&store, restore(), 200).await;
    assert_eq!(restored["kind"], "restore");
    assert_eq!(call(&store, request("GET", url, ""), 200).await, "before");
    let commits = json_call(&store, request("GET", "/commits?limit=1", ""), 200).await;
    assert_eq!(commits["next_cursor"], restored["id"]);
    let one = json_call(&store, request("GET", &format!("/commits/{old}"), ""), 200).await;
    assert_eq!(one["logical_bytes"], 6);
}

#[tokio::test]
async fn kortix_batch_checks_hashes_before_any_publication_and_retries_once() {
    let (_temp, store) = fixture();
    let v = store.create("demo", false).unwrap();
    let bulk = vec![42u8; upload::BLOCK as usize];
    let last = b"end";
    let a = hex::encode(Sha256::digest(&bulk));
    let b = hex::encode(Sha256::digest(last));
    let plan = json!({"overwrite":true,"files":[
        {"path":"/empty","size":0,"blocks":[]},
        {"path":"/nested/full","size":bulk.len()*2+3,"blocks":[a,a,b]},
        {"path":"/tail","size":3,"blocks":[b]}
    ]});
    let planned = json_call(
        &store,
        request("POST", "/files/upload", plan.to_string()),
        200,
    )
    .await;
    assert_eq!(planned["missing"].as_array().unwrap().len(), 2);
    assert_eq!(planned["reserved_bytes"], bulk.len() + 3);
    let url = format!("/files/upload/{}", planned["upload_id"].as_str().unwrap());
    let put = |hash: &str| format!("{url}/blocks/{hash}");
    let commit = || request("POST", &format!("{url}/commit"), "");
    call(&store, request("PUT", &put(&a), bulk.clone()), 204).await;
    call(&store, request("PUT", &put(&b), "bad"), 400).await;
    call(&store, request("PUT", &put(&"0".repeat(64)), "end"), 400).await;
    call(
        &store,
        request("PUT", &put(&a), vec![0u8; bulk.len() + 1]),
        413,
    )
    .await;
    call(&store, commit(), 409).await;
    assert_eq!(fs::read_dir(&v.root).unwrap().count(), 0);
    call(&store, request("PUT", &put(&b), "end"), 204).await;
    let reopened = Volumes {
        locks: Arc::default(),
        ..store.clone()
    };
    let (left, right) = tokio::join!(
        json_call(&reopened, commit(), 200),
        json_call(&reopened, commit(), 200)
    );
    assert_eq!(left["commit_id"], right["commit_id"]);
    assert_eq!(left["head_commit_id"], left["commit_id"]);
    assert_eq!(left["outcome"], "fast");
    assert_eq!(fs::read(v.root.join("tail")).unwrap(), last);
    assert_eq!(
        fs::read(v.root.join("nested/full")).unwrap(),
        [bulk.as_slice(), bulk.as_slice(), last].concat()
    );
    let info = json_call(&reopened, request("GET", "?include=usage", ""), 200).await;
    assert_eq!(info["logical_bytes"], bulk.len() * 2 + 6);
    assert_eq!(info["file_count"], 3);
    assert_eq!(info["head_commit_id"], left["commit_id"]);
    let usage = json_call(
        &reopened,
        request("GET", "/files/stat?path=/&include=usage", ""),
        200,
    )
    .await;
    assert_eq!(usage["type"], "dir");
    assert_eq!(usage["usage"]["bytes"], info["logical_bytes"]);
    assert!(
        json_call(&reopened, request("GET", "/files/upload", ""), 200).await["uploads"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn quota_path_collisions_move_and_conditional_uploads_fail_closed() {
    let (_temp, mut store) = fixture();
    store.quota = 4;
    let v = store.create("demo", false).unwrap();
    let note = "/files/content?path=/file";
    let write = json_call(&store, request("PUT", note, "1234"), 201).await;
    let refusal = json_call(
        &store,
        request("PUT", "/files/content?path=/other", "5"),
        403,
    )
    .await;
    assert_eq!(refusal["code"], "quota_exceeded");
    assert_eq!(refusal["max"], 4);
    assert_eq!(refusal["limit"], "bytes");
    let sha = hex::encode(Sha256::digest("12345"));
    let plan = |body: Value| request("POST", "/files/upload", body.to_string());
    call(
        &store,
        plan(json!({"files":[{"path":"/file","size":5,"blocks":[sha]}],"overwrite":true})),
        403,
    )
    .await;
    let empty = |path: &str| json!({"path":path,"size":0,"blocks":[]});
    for path in ["/../bad", "/", "/x//nested", "/x/.", "/x/child", "x"] {
        call(
            &store,
            plan(json!({"files":[empty("/x"),empty(path)]})),
            400,
        )
        .await;
    }
    call(
        &store,
        plan(json!({"files":[{"path":"too-big","size":upload::MAX_BYTES+1,"blocks":[]}]})),
        413,
    )
    .await;
    let bound = json_call(
        &store,
        plan(json!({"files":[empty("/planned")],"base_id":write["commit_id"]})),
        200,
    )
    .await;
    let url = format!("/files/upload/{}", bound["upload_id"].as_str().unwrap());
    call(
        &store,
        request("PUT", &format!("{note}&overwrite=true"), "1"),
        201,
    )
    .await;
    call(&store, request("POST", &format!("{url}/commit"), ""), 409).await;
    assert!(!v.root.join("planned").exists());
    call(&store, request("DELETE", &url, ""), 200).await;
    call(
        &store,
        request(
            "POST",
            "/files/move",
            r#"{"src":"/file","dst":"/new/place","overwrite":false}"#,
        ),
        200,
    )
    .await;
    assert_eq!(fs::read(v.root.join("new/place")).unwrap(), b"1");
    assert!(!v.root.join("file").exists());
}

#[tokio::test]
async fn failed_snapshot_rolls_back_replacements_directories_and_removals() {
    use std::os::unix::net::UnixListener;
    let (_temp, store) = fixture();
    let v = store.create("demo", false).unwrap();
    fs::write(v.root.join("existing"), "old").unwrap();
    fs::write(v.root.join("remove"), "keep").unwrap();
    let _socket = UnixListener::bind(v.root.join("socket")).unwrap();
    let plan = json!({"files":[{"path":"/existing","size":0,"blocks":[]},{"path":"/new/deep/file","size":0,"blocks":[]}],"removes":["/remove"],"overwrite":true});
    let info = json_call(
        &store,
        request("POST", "/files/upload", plan.to_string()),
        200,
    )
    .await;
    call(
        &store,
        request(
            "POST",
            &format!(
                "/files/upload/{}/commit",
                info["upload_id"].as_str().unwrap()
            ),
            "",
        ),
        422,
    )
    .await;
    assert_eq!(fs::read(v.root.join("existing")).unwrap(), b"old");
    assert_eq!(fs::read(v.root.join("remove")).unwrap(), b"keep");
    assert!(!v.root.join("new").exists());
}

#[tokio::test]
async fn stale_upload_cannot_write_into_a_reused_name() {
    let (_temp, store) = fixture();
    store.create("demo", false).unwrap();
    let (begin, started) = tokio::sync::oneshot::channel();
    let (resume, wait) = tokio::sync::oneshot::channel();
    let body = Body::from_stream(futures_util::stream::once(async move {
        begin.send(()).unwrap();
        wait.await.unwrap();
        Ok::<_, io::Error>("old volume")
    }));
    let req = request("PUT", "/files/content?path=/late", body);
    let old = store.clone();
    let upload = tokio::spawn(async move { old.handle(req, false).await.into_response() });
    started.await.unwrap();
    call(&store, request("DELETE", "", ""), 204).await;
    call(&store, request("PUT", "", ""), 201).await;
    resume.send(()).unwrap();
    assert_eq!(upload.await.unwrap().status(), 404);
    call(&store, request("GET", "/files/content?path=/late", ""), 404).await;
}

#[tokio::test]
async fn protected_paths_pending_upload_limits_and_expiry() {
    let (_temp, store) = fixture();
    let v = store.create("demo", false).unwrap();
    for target in ["/.sandport", "/.sandport/bin"] {
        let mounts = serde_json::from_value(json!({target:{"volume":"demo"}})).unwrap();
        assert!(store.mounts(&mounts).await.is_err());
    }
    assert!(directory(&v.root, "../", false).is_err());
    assert!(directory(&v.root, "a/../outside", true).is_err());
    let plan = || {
        request(
            "POST",
            "/files/upload",
            r#"{"files":[{"path":"/empty","size":0,"blocks":[]}]}"#,
        )
    };
    let first = json_call(&store, plan(), 200).await;
    for _ in 1..16 {
        call(&store, plan(), 200).await;
    }
    let refusal = store.handle(plan(), false).await.unwrap();
    assert_eq!(refusal.status(), 429);
    assert_eq!(refusal.headers()[header::RETRY_AFTER], "1");
    let id = first["upload_id"].as_str().unwrap();
    let dir = v.parent().join(id);
    let info = dir.join("reservation.json");
    let mut metadata: Value = serde_json::from_slice(&fs::read(&info).unwrap()).unwrap();
    metadata["expires_at"] = json!(Utc::now() - chrono::Duration::minutes(1));
    save_json(&info, &metadata).unwrap();
    call(&store, plan(), 200).await;
    assert!(!dir.exists());
    call(
        &store,
        request("POST", &format!("/files/upload/{id}/commit"), ""),
        404,
    )
    .await;
}

#[tokio::test]
async fn retained_history_and_live_writes_never_share_file_data() {
    let (_temp, store) = fixture();
    let v = store.create("demo", false).unwrap();
    let note = "/files/content?path=/note";
    let first = json_call(&store, request("PUT", note, "snapshot"), 201).await;
    let second = json_call(
        &store,
        request("PUT", "/files/content?path=/other", "second"),
        201,
    )
    .await;
    fs::write(v.root.join("note"), "edited while mounted").unwrap();
    for rev in [&first, &second] {
        let path = format!("{note}&at={}", rev["commit_id"].as_str().unwrap());
        assert_eq!(
            call(&store, request("GET", &path, ""), 200).await,
            "snapshot"
        );
    }
    for _ in 0..32 {
        call(
            &store,
            request("PUT", "/files/content?path=/other&overwrite=true", "x"),
            201,
        )
        .await;
    }
    assert_eq!(
        fs::read_dir(v.parent())
            .unwrap()
            .filter_map(|s| s.ok())
            .filter(|entry| entry.file_name().to_string_lossy().starts_with("cmt_"))
            .count(),
        32
    );
    let path = format!("{note}&at={}", first["commit_id"].as_str().unwrap());
    call(&store, request("GET", &path, ""), 404).await;
}

fn send(
    app: &Arc<crate::App>,
    method: &str,
    path: &str,
    body: &str,
) -> impl Future<Output = Response> + use<> {
    let req = Request::builder()
        .method(method)
        .uri(format!("/v1/{path}"))
        .header("authorization", format!("Bearer {}", app.config.key))
        .body(Body::from(body.to_owned()))
        .unwrap();
    crate::api::route(axum::extract::State(app.clone()), req)
}

#[tokio::test]
async fn volume_work_never_holds_admission() {
    let dir = tempfile::tempdir().unwrap();
    let app = crate::App::test(Config::test(dir.path().to_owned())).await;
    call(&app.volumes, request("PUT", "", ""), 201).await;
    let create = r#"{"volumes":{"/data":{"volume":"demo"}}}"#;
    // A long commit holds the volume. Nothing may reach the container engine before the test ends.
    let _commit = app.volumes.lock("demo").await;
    for (method, path, body) in [
        ("GET", "volumes/demo/mounts", ""),
        ("POST", "sandboxes", create),
        ("POST", "volumes/demo/restore", r#"{"to":"head"}"#),
        ("DELETE", "volumes/demo", ""),
    ] {
        let wait = std::time::Duration::from_millis(200);
        let mut pending = std::pin::pin!(send(&app, method, path, body));
        assert!(tokio::time::timeout(wait, &mut pending).await.is_err());
        assert!(app.admission.try_lock().is_ok(), "{method} {path}");
    }
    // The volume stays unavailable to new sandboxes until its restore and deletion finish.
    let refused = send(&app, "POST", "sandboxes", create).await;
    assert_eq!(refused.status(), 409);
    claimed(refused).await;
}

async fn claimed(response: Response) {
    let body = to_bytes(response.into_body(), 8192).await.unwrap();
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["code"], "volume_busy");
    assert_eq!(body["error"], "Volume is being restored or deleted");
}

const RESTORE: &str = r#"{"to":"head"}"#;

// Records belong to Docker, so this backend's creates stop at the first save and never reach an engine.
async fn planning_app(dir: &tempfile::TempDir) -> Arc<crate::App> {
    let mut config = Config::test(dir.path().to_owned());
    config.backend = "gvisor".into();
    let app = crate::App::test(config).await;
    for name in ["demo", "slow"] {
        let volume = send(&app, "PUT", &format!("volumes/{name}"), "").await;
        assert_eq!(volume.status(), 201);
    }
    app
}

// Planning creates the subdirectory. A restored or new volume lacks it until the next plan.
fn planned(app: &crate::App) -> bool {
    let volume = app.volumes.lookup("demo").unwrap();
    volume.is_some_and(|v| v.root.join("sub").is_dir())
}

#[tokio::test]
async fn sandboxes_never_use_a_plan_from_before_a_restore_or_deletion() {
    for (recreate, rounds, status) in [(false, 1, 500), (true, 1, 500), (false, 3, 409)] {
        let dir = tempfile::tempdir().unwrap();
        let app = planning_app(&dir).await;
        let mut slow = app.volumes.lock("slow").await;
        let body = r#"{"volumes":{"/a":{"volume":"demo","subdir":"/sub"},"/b":{"volume":"slow"}}}"#;
        let create = tokio::spawn(send(&app, "POST", "sandboxes", body));
        for _ in 0..rounds {
            let wait = std::time::Duration::from_secs(5);
            tokio::time::timeout(wait, async {
                while !planned(&app) {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("volume was not planned again");
            if recreate {
                // Without this marker, deletion has no Docker volume to remove.
                fs::remove_file(app.volumes.dir.join("demo/.docker")).unwrap();
                let deleted = send(&app, "DELETE", "volumes/demo", "").await;
                assert_eq!(deleted.status(), 204);
                let created = send(&app, "PUT", "volumes/demo", "").await;
                assert_eq!(created.status(), 201);
            } else {
                let restored = send(&app, "POST", "volumes/demo/restore", RESTORE).await;
                assert_eq!(restored.status(), 200);
            }
            assert!(!planned(&app));
            // The create is first in line for the volume, then this test holds it again.
            drop(slow);
            slow = app.volumes.lock("slow").await;
        }
        drop(slow);
        let response = create.await.unwrap();
        assert_eq!(response.status(), status);
        if status == 409 {
            claimed(response).await;
        } else {
            assert!(planned(&app), "stale plan, recreate: {recreate}");
        }
    }
}

#[tokio::test]
async fn live_mounts_never_use_a_plan_from_before_a_restore() {
    let dir = tempfile::tempdir().unwrap();
    let app = planning_app(&dir).await;
    let wait = std::time::Duration::from_millis(100);
    // Admission is granted in order: the restore, this test, then the mount.
    let first = app.admission.lock().await;
    let restore = tokio::spawn(send(&app, "POST", "volumes/demo/restore", RESTORE));
    tokio::time::sleep(wait).await;
    let mut second = std::pin::pin!(app.admission.lock());
    assert!(tokio::time::timeout(wait, &mut second).await.is_err());
    let request = serde_json::from_value(json!({"volume":"demo","subdir":"/sub"})).unwrap();
    let mut mount = std::pin::pin!(app.plan_mount("/drives/a", request));
    assert!(tokio::time::timeout(wait, &mut mount).await.is_err());
    assert!(planned(&app));
    drop(first);
    assert_eq!(restore.await.unwrap().status(), 200);
    assert!(!planned(&app));
    drop(second.await);
    drop(mount.await.unwrap());
    assert!(planned(&app));
}

#[tokio::test(start_paused = true)]
async fn trickling_uploads_have_a_deadline() {
    let dir = tempfile::tempdir().unwrap();
    let body = futures_util::stream::unfold((), |()| async {
        tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        Some((Ok::<_, std::io::Error>("x"), ()))
    });
    let req = Request::new(Body::from_stream(body));
    let slow = writes::stage(req, dir.path(), FILE_LIMIT);
    let slow = tokio::time::timeout(std::time::Duration::from_secs(7200), slow).await;
    assert_eq!(slow.expect("upload never ended").unwrap_err().status, 408);
}

#[tokio::test]
async fn work_on_one_volume_never_blocks_another_name() {
    let (_temp, store) = fixture();
    // Keep every lock, so that any fixed number of shared locks below 256 must run out.
    let mut busy = Vec::new();
    for i in 0..256 {
        let name = format!("tenant-{i}");
        let free = tokio::time::timeout(std::time::Duration::from_secs(1), store.lock(&name));
        busy.push(free.await.expect("the lock is shared with another name"));
    }
}

// Relative calls let a guest nest folders far beyond PATH_MAX.
fn nest(root: &Path, name: &str, depth: usize) -> File {
    let mut dir = File::open(root).unwrap();
    for _ in 0..depth {
        mkdirat(&dir, name, Mode::from_raw_mode(0o755)).unwrap();
        dir = child_dir(&dir, name.as_ref()).unwrap();
    }
    dir
}

#[test]
fn deleting_deeply_nested_folders_does_not_crash_the_server() {
    // A small stack overflows at a depth that is cheap to create. Servers use 2 MiB per thread.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .thread_stack_size(256 << 10)
        .build()
        .unwrap();
    let (temp, store) = fixture();
    let v = store.create("demo", false).unwrap();
    fs::create_dir(v.root.join("top")).unwrap();
    nest(&v.root.join("top"), "d", 1600);
    let remove = request("DELETE", "/files?path=/top&recursive=true", "");
    runtime.block_on(call(&store, remove, 200));
    nest(&v.root, "d", 1600);
    runtime.block_on(call(&store, request("DELETE", "", ""), 204));
    assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 0);
}

#[tokio::test]
async fn read_only_folders_do_not_leak_history_or_deleted_volumes() {
    let (temp, store) = fixture();
    let v = store.create("demo", false).unwrap();
    // Go writes its module cache with read-only folders.
    let module = v.root.join("pkg/mod");
    fs::create_dir_all(&module).unwrap();
    fs::write(module.join("go.mod"), "module x").unwrap();
    fs::set_permissions(&module, Permissions::from_mode(0o555)).unwrap();
    for _ in 0..34 {
        call(
            &store,
            request("PUT", "/files/content?path=/other&overwrite=true", "x"),
            201,
        )
        .await;
    }
    let commits = fs::read_dir(v.parent())
        .unwrap()
        .filter(|e| {
            e.as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("cmt_")
        })
        .count();
    assert_eq!(commits, 32);
    call(&store, request("DELETE", "", ""), 204).await;
    assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 0);
}

#[tokio::test]
async fn restart_reclaims_work_interrupted_by_a_crash() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config::test(dir.path().to_path_buf());
    let store = Volumes::new(&config).unwrap();
    let v = store.create("demo", false).unwrap();
    call(
        &store,
        request("PUT", "/files/content?path=/note", "keep"),
        201,
    )
    .await;
    let kept = fs::read_dir(v.parent()).unwrap().count();
    let root = dir.path().join("volumes");
    let orphan = v.parent().join(format!("cmt_{}", id()));
    for lost in [
        root.join(".tmpTrash"),
        v.parent().join(".tmpStage"),
        orphan.clone(),
    ] {
        fs::create_dir_all(lost.join("files/deep")).unwrap();
        fs::write(lost.join("files/deep/data"), "leaked").unwrap();
    }
    fs::write(root.join(".tmpUpload"), "leaked").unwrap();
    fs::create_dir(v.root.join(".tmpGuest")).unwrap();
    let store = Volumes::new(&config).unwrap();
    // Writers in other tests can hold up the thread that removes this.
    for _ in 0..1000 {
        if fs::read_dir(v.parent()).unwrap().count() == kept
            && fs::read_dir(&root).unwrap().count() == 1
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(fs::read_dir(v.parent()).unwrap().count(), kept);
    assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
    assert!(v.root.join(".tmpGuest").exists());
    let note = call(
        &store,
        request("GET", "/files/content?path=/note&at=head", ""),
        200,
    );
    assert_eq!(note.await, "keep");
}

#[tokio::test]
async fn an_interrupted_upload_cleanup_does_not_block_later_batches() {
    let (_temp, store) = fixture();
    let v = store.create("demo", false).unwrap();
    // A crash can stop directory removal after reservation.json is gone.
    let half = v.parent().join(format!("upl_{}", id()));
    fs::create_dir(&half).unwrap();
    fs::write(half.join("0".repeat(64)), "block").unwrap();
    let plan = r#"{"files":[{"path":"/empty","size":0,"blocks":[]}]}"#;
    call(&store, request("POST", "/files/upload", plan), 200).await;
    call(&store, request("GET", "/files/upload", ""), 200).await;
    assert!(!half.exists());
}

// Bytes that a host crash would lose, or None if the kernel cannot tell.
fn unsaved(path: &Path) -> Option<u64> {
    let file = File::open(path).unwrap();
    let range = [0u64; 2];
    let mut stat = [0u64; 5];
    // SAFETY: cachestat reads two and writes five u64 values, matching both arrays.
    let done =
        unsafe { libc::syscall(451, file.as_raw_fd(), range.as_ptr(), stat.as_mut_ptr(), 0) };
    (done == 0).then_some(stat[1] + stat[2])
}

#[tokio::test]
async fn acknowledged_writes_and_history_are_on_disk() {
    let (_temp, store) = fixture();
    let v = store.create("demo", false).unwrap();
    assert_eq!(unsaved(&v.parent().join("id")).unwrap_or(0), 0);
    let note = "/files/content?path=/note&overwrite=true";
    let saved = json_call(&store, request("PUT", note, vec![7; 1 << 20]), 201).await;
    let commit = v.parent().join(saved["commit_id"].as_str().unwrap());
    for path in [v.root.join("note"), commit.join("files/note")] {
        assert_eq!(unsaved(&path).unwrap_or(0), 0, "{}", path.display());
    }
    let sha = hex::encode(Sha256::digest("block"));
    let files: Vec<_> = (0..100)
        .map(|i| json!({"path":format!("/many/{i}"),"size":5,"blocks":[sha]}))
        .collect();
    let plan = json!({ "files": files }).to_string();
    let plan = json_call(&store, request("POST", "/files/upload", plan), 200).await;
    let url = format!("/files/upload/{}", plan["upload_id"].as_str().unwrap());
    call(
        &store,
        request("PUT", &format!("{url}/blocks/{sha}"), "block"),
        204,
    )
    .await;
    let saved = json_call(&store, request("POST", &format!("{url}/commit"), ""), 200).await;
    let commit = v.parent().join(saved["commit_id"].as_str().unwrap());
    for i in 0..100 {
        for root in [&v.root, &commit.join("files")] {
            assert_eq!(unsaved(&root.join(format!("many/{i}"))).unwrap_or(0), 0);
        }
    }
}

#[test]
fn history_never_keeps_an_older_copy_of_a_file_edited_during_a_commit() {
    let (_temp, store) = fixture();
    let v = store.create("demo", false).unwrap();
    let note = v.root.join("note");
    let saved = |commit: &Value| {
        let (root, _) = v.snapshot(commit).unwrap();
        fs::read_to_string(root.join("note")).unwrap()
    };
    for i in 0..60u64 {
        fs::write(&note, "before").unwrap();
        std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(std::time::Duration::from_micros(i * 50));
                let file = File::options().write(true).open(&note).unwrap();
                std::os::unix::fs::FileExt::write_all_at(&file, b"after!", 0).unwrap();
            });
            // A conflict with the guest is allowed. A stale copy is not.
            let _ = v.record("api", 0, 0, None);
        });
        let commit = v.record("api", 0, 0, None).unwrap();
        assert_eq!(saved(&commit), "after!", "attempt {i}");
    }
}

#[test]
fn history_sees_later_writes_through_a_guest_memory_map() {
    let (temp, store) = fixture();
    // tmpfs never updates timestamps for mapped writes.
    if rustix::fs::statfs(temp.path()).unwrap().f_type == 0x0102_1994 {
        return;
    }
    let v = store.create("demo", false).unwrap();
    let note = v.root.join("note");
    fs::write(&note, "a").unwrap();
    let file = File::options().read(true).write(true).open(&note).unwrap();
    // SAFETY: the one-byte shared mapping stays valid for the test and is only used here.
    let map = unsafe {
        let access = libc::PROT_READ | libc::PROT_WRITE;
        libc::mmap(
            std::ptr::null_mut(),
            1,
            access,
            libc::MAP_SHARED,
            file.as_raw_fd(),
            0,
        )
    };
    assert_ne!(map, libc::MAP_FAILED);
    for byte in *b"bc" {
        // SAFETY: as above.
        unsafe { map.cast::<u8>().write_volatile(byte) };
        let commit = v.record("api", 0, 0, None).unwrap();
        let (root, _) = v.snapshot(&commit).unwrap();
        assert_eq!(fs::read(root.join("note")).unwrap(), [byte]);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn conditional_write_never_discards_a_concurrent_guest_edit() {
    let (_temp, mut store) = fixture();
    store.quota = 1 << 30;
    let v = store.create("demo", false).unwrap();
    // The quota walk is the gap between the version check and publication.
    for i in 0..3000 {
        fs::write(v.root.join(format!("f{i}")), []).unwrap();
    }
    let note = v.root.join("note");
    for i in 0..30u64 {
        fs::write(&note, "original").unwrap();
        let stat = json_call(&store, request("GET", "/files/stat?path=/note", ""), 200).await;
        let mut save = request("PUT", "/files/content?path=/note&overwrite=true", "api");
        let etag = stat["version"].as_str().unwrap().parse().unwrap();
        save.headers_mut().insert(header::IF_MATCH, etag);
        let (root, target) = (v.root.clone(), note.clone());
        let guest = std::thread::spawn(move || {
            fs::write(root.join("edit"), "guest").unwrap();
            std::thread::sleep(std::time::Duration::from_micros(i * 300));
            fs::rename(root.join("edit"), target).unwrap();
        });
        let status = store.handle(save, false).await.into_response().status();
        guest.join().unwrap();
        // The guest saved last, or its edit made the API request stale.
        assert_eq!(fs::read_to_string(&note).unwrap(), "guest", "{status}");
    }
}

#[test]
fn usage_and_listing_tolerate_files_a_guest_deletes_meanwhile() {
    let (_temp, store) = fixture();
    let v = store.create("demo", false).unwrap();
    let stop = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|s| {
        s.spawn(|| {
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                for i in 0..50 {
                    let dir = v.root.join(format!("d{i}"));
                    fs::create_dir(&dir).unwrap();
                    fs::write(dir.join("f"), "x").unwrap();
                }
                for i in 0..50 {
                    fs::remove_dir_all(v.root.join(format!("d{i}"))).unwrap();
                }
            }
        });
        let results: Vec<_> = (0..300)
            .map(|_| {
                let root = File::open(&v.root).unwrap();
                (
                    v.info("demo", true).map(drop),
                    listing(root, "/", &HashMap::new(), true).map(drop),
                )
            })
            .collect();
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let failed = |r: &Result<()>| r.is_err();
        assert_eq!(results.iter().filter(|r| failed(&r.0)).count(), 0, "usage");
        assert_eq!(
            results.iter().filter(|r| failed(&r.1)).count(),
            0,
            "listing"
        );
    });
}

#[test]
fn long_guest_paths_cannot_exhaust_server_memory() {
    let (_temp, store) = fixture();
    let v = store.create("demo", false).unwrap();
    let dir = nest(&v.root, &"d".repeat(249), 16);
    openat(&dir, "file", OFlags::CREATE, Mode::RUSR).unwrap();
    for i in 0..17_000 {
        rustix::fs::linkat(
            &dir,
            "file",
            &dir,
            format!("{i}"),
            rustix::fs::AtFlags::empty(),
        )
        .unwrap();
    }
    assert_eq!(v.info("demo", true).unwrap()["too_large"], true);
    assert_eq!(v.record("api", 0, 0, None).unwrap_err().status, 413);
}

#[test]
fn listing_a_deep_tree_uses_few_descriptors() {
    const CHILD: &str = "SANDPORT_TEST_LISTING";
    if std::env::var_os(CHILD).is_none() {
        // Resource limits apply to a process, so measure in a separate one.
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "--nocapture"])
            .arg("volumes::tests::listing_a_deep_tree_uses_few_descriptors")
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        return;
    }
    let (_temp, store) = fixture();
    let v = store.create("demo", false).unwrap();
    let mut dir = File::open(&v.root).unwrap();
    for _ in 0..100 {
        mkdirat(&dir, "a", Mode::RWXU).unwrap();
        for i in 0..2 {
            openat(&dir, format!("z{i}"), OFlags::CREATE, Mode::RUSR).unwrap();
        }
        dir = child_dir(&dir, "a".as_ref()).unwrap();
    }
    let limit = rustix::process::Rlimit {
        current: Some(64),
        maximum: Some(64),
    };
    rustix::process::setrlimit(rustix::process::Resource::Nofile, limit).unwrap();
    let root = File::open(&v.root).unwrap();
    let page = listing(root, "/", &HashMap::new(), true).unwrap();
    assert_eq!(page["entries"].as_array().unwrap().len(), 300);
}

// Call back with the name of each entry in a folder that sees one of these events.
fn on_event(dir: &Path, events: rustix::fs::inotify::WatchFlags) -> impl FnMut() -> String + use<> {
    use rustix::fs::inotify::{CreateFlags, Reader, add_watch, init};
    let fd = init(CreateFlags::CLOEXEC).unwrap();
    add_watch(&fd, dir, events).unwrap();
    let mut queue = std::collections::VecDeque::new();
    move || {
        while queue.is_empty() {
            let mut buf = [std::mem::MaybeUninit::uninit(); 4096];
            let mut reader = Reader::new(&fd, &mut buf);
            loop {
                let event = reader.next().unwrap();
                queue.extend(event.file_name().map(|n| n.to_str().unwrap().to_owned()));
                if reader.is_buffer_empty() {
                    break;
                }
            }
        }
        queue.pop_front().unwrap()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rollback_keeps_what_a_guest_saved_meanwhile() {
    use rustix::fs::inotify::WatchFlags;
    use std::os::unix::net::UnixListener;
    let (_temp, store) = fixture();
    let v = store.create("demo", false).unwrap();
    // The commit finds the socket last, after enough copying for a guest to act.
    for i in 0..300 {
        fs::write(v.root.join(format!("f{i}")), "x").unwrap();
    }
    fs::create_dir(v.root.join("last")).unwrap();
    let _socket = UnixListener::bind(v.root.join("last/socket")).unwrap();
    let note = "/files/content?path=/note";
    let replace = format!("{note}&overwrite=true");
    let moving = r#"{"src":"/note","dst":"/moved"}"#;
    let mut wrong = vec![];
    for (case, req, exists, watch, save, expected) in [
        (
            "replace",
            request("PUT", &replace, "api"),
            true,
            "note",
            "note",
            [Some("guest"), None],
        ),
        (
            "create",
            request("PUT", note, "api"),
            false,
            "note",
            "note",
            [Some("guest"), None],
        ),
        (
            "remove",
            request("DELETE", "/files?path=/note", ""),
            true,
            "note",
            "note",
            [Some("guest"), None],
        ),
        (
            "remove a link to a folder",
            request("DELETE", "/files?path=/note", ""),
            true,
            "note",
            "note",
            [Some("guest"), None],
        ),
        (
            "move, new source",
            request("POST", "/files/move", moving),
            true,
            "moved",
            "note",
            [Some("guest"), Some("old")],
        ),
        (
            "move, new target",
            request("POST", "/files/move", moving),
            true,
            "moved",
            "moved",
            [None, Some("guest")],
        ),
    ] {
        for name in ["note", "moved"] {
            let _ = fs::remove_file(v.root.join(name));
        }
        if case == "remove a link to a folder" {
            symlink(v.parent(), v.root.join("note")).unwrap();
        } else if exists {
            fs::write(v.root.join("note"), "old").unwrap();
        }
        let edit = v.parent().join("edit");
        fs::write(&edit, "guest").unwrap();
        let mut next = on_event(&v.root, WatchFlags::MOVED_TO | WatchFlags::MOVED_FROM);
        let target = v.root.join(save);
        let guest = std::thread::spawn(move || {
            while next() != watch {}
            fs::rename(edit, target).unwrap();
        });
        call(&store, req, 422).await;
        guest.join().unwrap();
        let found = ["note", "moved"].map(|name| fs::read_to_string(v.root.join(name)).ok());
        if found.each_ref().map(|s| s.as_deref()) != expected {
            wrong.push((case, found));
        }
    }
    assert!(wrong.is_empty(), "{wrong:?}");
}

// Time a commit while a guest changes each file just before the commit reaches it.
fn chased_commit(files: usize) -> std::time::Duration {
    use rustix::fs::inotify::WatchFlags;
    let mut longest = std::time::Duration::ZERO;
    // On a busy machine the guest is too late for a file every time and only causes conflicts.
    for _ in 0..20 {
        let (_temp, store) = fixture();
        let v = store.create("demo", false).unwrap();
        for i in 0..files {
            fs::write(v.root.join(format!("f{i}")), "x").unwrap();
        }
        let order: Vec<_> = fs::read_dir(&v.root)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        let (root, last) = (v.root.clone(), v.root.join(order.last().unwrap()));
        let mut next = on_event(&v.root, WatchFlags::OPEN);
        let guest = std::thread::spawn(move || {
            loop {
                let name = next();
                let i = order.iter().position(|n| *n == name).unwrap();
                let Some(ahead) = order.get(i + 2) else {
                    return;
                };
                fs::set_permissions(root.join(ahead), Permissions::from_mode(0o644)).unwrap();
            }
        });
        let start = std::time::Instant::now();
        let commit = v.record("api", 0, 0, None);
        longest = longest.max(start.elapsed());
        File::open(last).unwrap();
        guest.join().unwrap();
        match commit {
            Ok(_) => break,
            Err(e) => assert_eq!(e.status, 409),
        }
    }
    longest
}

#[test]
fn a_guest_cannot_stretch_a_commit() {
    let elapsed = chased_commit(300);
    // Waiting for a clock tick at each file would take six seconds. A busy disk can take a few.
    assert!(elapsed < std::time::Duration::from_secs(5), "{elapsed:?}");
}

fn conflicts_with_a_busy_file(v: &Volume, commits: usize) -> usize {
    let stop = std::sync::atomic::AtomicBool::new(false);
    let note = v.root.join("note");
    fs::write(&note, "0").unwrap();
    std::thread::scope(|s| {
        s.spawn(|| {
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                let file = File::options().write(true).open(&note).unwrap();
                std::os::unix::fs::FileExt::write_all_at(&file, b"1", 0).unwrap();
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        });
        let failed = (0..commits).filter(|_| v.record("api", 0, 0, None).is_err());
        let failed = failed.count();
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        failed
    })
}

#[test]
fn a_busy_guest_file_does_not_block_commits() {
    let (_temp, store) = fixture();
    let v = store.create("demo", false).unwrap();
    let failed = conflicts_with_a_busy_file(&v, 20);
    assert!(failed < 10, "{failed} of 20 commits failed");
}

#[test]
fn a_guest_lease_cannot_stall_a_commit() {
    let (_temp, store) = fixture();
    let v = store.create("demo", false).unwrap();
    fs::write(v.root.join("note"), "x").unwrap();
    let note = File::options()
        .write(true)
        .open(v.root.join("note"))
        .unwrap();
    // SAFETY: plain fcntl calls on an open file. 10 is F_SETSIG, and SIGURG is ignored by default.
    unsafe {
        assert_eq!(libc::fcntl(note.as_raw_fd(), 10, libc::SIGURG), 0);
        assert_eq!(
            libc::fcntl(note.as_raw_fd(), libc::F_SETLEASE, libc::F_WRLCK),
            0
        );
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let store = store.clone();
    std::thread::spawn(move || {
        let v = store.lookup("demo").unwrap().unwrap();
        tx.send(v.record("api", 0, 0, None).map_err(|e| e.status))
    });
    let commit = rx.recv_timeout(std::time::Duration::from_secs(5));
    assert_eq!(
        commit.expect("the commit waits for the lease").unwrap_err(),
        409
    );
}

#[test]
fn a_file_deleted_during_a_commit_is_a_conflict() {
    let (_temp, store) = fixture();
    let v = store.create("demo", false).unwrap();
    let stop = std::sync::atomic::AtomicBool::new(false);
    let codes = std::thread::scope(|s| {
        for id in 0..2 {
            let (root, stop) = (&v.root, &stop);
            s.spawn(move || {
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    for i in 0..40 {
                        fs::write(root.join(format!("{id}-{i}")), "x").unwrap();
                        symlink("x", root.join(format!("{id}-{i}-link"))).unwrap();
                    }
                    for i in 0..40 {
                        fs::remove_file(root.join(format!("{id}-{i}"))).unwrap();
                        fs::remove_file(root.join(format!("{id}-{i}-link"))).unwrap();
                    }
                }
            });
        }
        let start = std::time::Instant::now();
        let mut codes = BTreeSet::new();
        while start.elapsed().as_secs() < 3 {
            codes.extend(
                v.record("api", 0, 0, None)
                    .err()
                    .map(|e| (e.status, e.code)),
            );
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        codes
    });
    assert!(
        codes.iter().all(|c| *c == (409, "file_changed")),
        "{codes:?}"
    );
}

#[tokio::test]
async fn the_volume_list_does_not_wait_for_a_busy_volume() {
    let (_temp, store) = fixture();
    let v = store.create("demo", false).unwrap();
    let _busy = store.lock("demo").await;
    let list = Request::get("/v1/volumes").body(Body::empty()).unwrap();
    let list = json_call(&store, list, 200);
    let list = tokio::time::timeout(std::time::Duration::from_secs(5), list).await;
    assert_eq!(
        list.expect("list waits for a volume")["volumes"][0]["id"],
        v.id
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_volume_list_survives_concurrent_deletion() {
    let (_temp, store) = fixture();
    let other = store.clone();
    let churn = tokio::spawn(async move {
        for _ in 0..60 {
            other.create("demo", true).unwrap();
            call(&other, request("DELETE", "", ""), 204).await;
        }
    });
    while !churn.is_finished() {
        let list = Request::get("/v1/volumes").body(Body::empty()).unwrap();
        json_call(&store, list, 200).await;
    }
    churn.await.unwrap();
}

#[tokio::test]
async fn folders_a_guest_kept_writing_to_are_removed_later() {
    let (_temp, store) = fixture();
    let v = store.create("demo", false).unwrap();
    fs::create_dir(v.root.join("busy")).unwrap();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    // Reuse a few names, or a slow removal leaves more folders than the test can wait for.
    let writers: Vec<_> = (0..4)
        .map(|writer| {
            let (held, stop) = (File::open(v.root.join("busy")).unwrap(), stop.clone());
            std::thread::spawn(move || {
                for i in 0.. {
                    if stop.load(std::sync::atomic::Ordering::Relaxed) {
                        return;
                    }
                    let _ = mkdirat(&held, format!("{writer}-{}", i % 64), Mode::RWXU);
                }
            })
        })
        .collect();
    call(
        &store,
        request("DELETE", "/files?path=/busy&recursive=true", ""),
        200,
    )
    .await;
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    for writer in writers {
        writer.join().unwrap();
    }
    // One thread does this for all tests, and writers in other tests can hold it up.
    for _ in 0..800 {
        let staging = |e: io::Result<fs::DirEntry>| {
            e.unwrap().file_name().to_string_lossy().starts_with(".tmp")
        };
        if !fs::read_dir(v.parent()).unwrap().any(staging) {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("staging was never removed");
}

#[tokio::test]
async fn startup_cleanup_and_deletion_can_overlap() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config::test(dir.path().to_path_buf());
    let store = Volumes::new(&config).unwrap();
    for _ in 0..20 {
        let v = store.create("demo", false).unwrap();
        for i in 0..5 {
            let lost = v.parent().join(format!(".tmp{i}/a/b/c"));
            fs::create_dir_all(&lost).unwrap();
            for j in 0..20 {
                fs::write(lost.join(format!("{j}")), []).unwrap();
            }
        }
        let restarted = Volumes::new(&config).unwrap();
        call(&restarted, request("DELETE", "", ""), 204).await;
    }
    for _ in 0..200 {
        if fs::read_dir(dir.path().join("volumes")).unwrap().count() == 0 {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("deleted volumes are still on disk");
}

// The owner of a folder can always delete from it. A locked parent gives the same error as a
// folder of another user.
fn locked() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(".tmpTrash");
    fs::create_dir_all(path.join("deleted")).unwrap();
    fs::set_permissions(dir.path(), Permissions::from_mode(0o500)).unwrap();
    let error = remove_tree(&path).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::PermissionDenied);
    (dir, path)
}

#[tokio::test]
async fn a_folder_of_another_user_is_kept_until_a_helper_empties_it() {
    let (dir, path) = locked();
    let calls = std::cell::Cell::new(0);
    let replies = [Err("no image".to_owned()), Ok(false), Ok(true), Ok(true)];
    collect(path.clone(), async |target: &Path| {
        assert_eq!(target, path);
        assert!(path.exists());
        let call = calls.replace(calls.get() + 1);
        // The third reply is wrong, because the folder still cannot be removed.
        if call == 3 {
            fs::set_permissions(dir.path(), Permissions::from_mode(0o700)).unwrap();
        }
        replies[call].clone()
    })
    .await;
    assert_eq!(calls.get(), 4);
    assert!(!path.exists());
}

#[tokio::test]
async fn only_a_permission_error_needs_a_helper() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(".tmpTrash");
    let unused = async |_: &Path| panic!("started a helper");
    collect(path.clone(), unused).await;
    fs::create_dir_all(path.join("deleted")).unwrap();
    collect(path.clone(), unused).await;
    assert!(!path.exists());
    fs::write(&path, "upload").unwrap();
    collect(path.clone(), unused).await;
    assert!(!path.exists());
}

#[test]
fn without_a_helper_a_permission_error_is_reported() {
    let (dir, path) = locked();
    for result in [discard(&path), remove_folder(&path)] {
        assert_eq!(result.unwrap_err().kind(), ErrorKind::PermissionDenied);
    }
    fs::set_permissions(dir.path(), Permissions::from_mode(0o700)).unwrap();
    remove_folder(&path).unwrap();
    assert!(!path.exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_name_never_gets_two_locks() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let (_temp, store) = fixture();
    let held = Arc::new(AtomicBool::new(false));
    let tasks = (0..8).map(|_| {
        let (store, held) = (store.clone(), held.clone());
        tokio::spawn(async move {
            for _ in 0..500 {
                let _guard = store.lock("demo").await;
                assert!(!held.swap(true, Ordering::SeqCst));
                tokio::task::yield_now().await;
                held.store(false, Ordering::SeqCst);
            }
        })
    });
    for task in futures_util::future::join_all(tasks).await {
        task.unwrap();
    }
    let _other = store.lock("other").await;
    assert_eq!(
        store.locks.lock().unwrap().len(),
        1,
        "unused names are kept"
    );
}

#[tokio::test(start_paused = true)]
async fn an_expired_upload_keeps_no_file_and_no_slot() {
    let (_temp, store) = fixture();
    call(&store, request("PUT", "", ""), 201).await;
    let body = futures_util::stream::unfold((), |()| async {
        tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        Some((Ok::<_, std::io::Error>("x"), ()))
    });
    let slow = request("PUT", "/files/content?path=/a", Body::from_stream(body));
    assert_eq!(store.handle(slow, false).await.unwrap_err().status, 408);
    assert_eq!(store.transfers.available_permits(), 16);
    let names = fs::read_dir(&store.dir).unwrap();
    let names: Vec<_> = names.map(|e| e.unwrap().file_name()).collect();
    assert_eq!(names, ["demo"]);
}

#[tokio::test]
async fn a_deletion_interrupted_by_a_guest_frees_the_name_after_one_attempt() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let dir = tempfile::tempdir().unwrap();
    let app = crate::App::test(Config::test(dir.path().to_owned())).await;
    call(&app.volumes, request("PUT", "", ""), 201).await;
    let old = app.volumes.lookup("demo").unwrap().unwrap();
    // A process that outlived its mount still holds this folder open.
    let stop = Arc::new(AtomicBool::new(false));
    let writers: Vec<_> = (0..4)
        .map(|_| {
            let (held, stop) = (File::open(&old.root).unwrap(), stop.clone());
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let _ = mkdirat(&held, id(), Mode::RWXU);
                }
            })
        })
        .collect();
    let started = std::time::Instant::now();
    let deleted = send(&app, "DELETE", "volumes/demo", "").await;
    let elapsed = started.elapsed();
    // The name and the claim are free while the background removal still works.
    let free = app.volume_free(&*app.boxes.lock().await, "demo", false);
    call(&app.volumes, request("PUT", "", ""), 201).await;
    let file = "/files/content?path=/a";
    call(&app.volumes, request("PUT", file, "new"), 201).await;
    stop.store(true, Ordering::Relaxed);
    for writer in writers {
        writer.join().unwrap();
    }
    assert_eq!(deleted.status(), 204);
    assert!(free.is_ok());
    assert!(
        elapsed < 2 * crate::local::PATIENCE,
        "held the claim for {elapsed:?}"
    );
    for _ in 0..800 {
        if fs::read_dir(&app.volumes.dir).unwrap().count() == 1 {
            assert_eq!(
                call(&app.volumes, request("GET", file, ""), 200).await,
                "new"
            );
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("the deleted volume was never removed");
}

// Contents of every regular file that a guest can see.
fn visible(v: &Volume) -> Vec<String> {
    let mut found = vec![];
    let mut folders = vec![v.root.clone()];
    while let Some(folder) = folders.pop() {
        for item in fs::read_dir(folder).unwrap() {
            let item = item.unwrap();
            if item.file_type().unwrap().is_dir() {
                folders.push(item.path());
            } else if item.file_type().unwrap().is_file() {
                found.push(fs::read_to_string(item.path()).unwrap());
            }
        }
    }
    found
}

#[test]
fn rollback_destroys_nothing_at_any_step() {
    use std::{cell::Cell, os::unix::net::UnixListener, panic, rc::Rc};
    let (_temp, store) = fixture();
    let v = store.create("demo", false).unwrap();
    let note = HashMap::from([
        ("path".to_string(), "/note".to_string()),
        ("overwrite".to_string(), "true".to_string()),
        ("recursive".to_string(), "true".to_string()),
    ]);
    let write = || {
        let mut temp = NamedTempFile::new_in(&store.dir).unwrap();
        temp.write_all(b"api").unwrap();
        v.write_file(&note, &Default::default(), temp)
    };
    let remove = || v.remove(&note);
    let rename = || v.move_file(json!({"src":"/note","dst":"/moved"}));

    // Run a request that fails. The guest acts at one step, and the server can die at another.
    let run = |act: &dyn Fn() -> Result<Response>,
               original: &str,
               guest: (&[usize], &[&str], bool),
               crash: Option<usize>| {
        fs::remove_dir_all(&v.root).unwrap();
        fs::create_dir(&v.root).unwrap();
        let _socket = UnixListener::bind(v.root.join("socket")).unwrap();
        match original {
            "file" => fs::write(v.root.join("note"), "old").unwrap(),
            "folder" => {
                fs::create_dir(v.root.join("note")).unwrap();
                fs::write(v.root.join("note/inside"), "old").unwrap();
            }
            _ => (),
        }
        let edit = v.parent().join("edit");
        let targets: Vec<_> = guest.1.iter().map(|name| v.root.join(name)).collect();
        let (turns, replaces) = (guest.0.to_vec(), guest.2);
        let steps = Rc::new(Cell::new(0));
        let count = steps.clone();
        writes::GUEST.set(Some(Box::new(move || {
            let now = count.replace(count.get() + 1);
            for target in targets.iter().filter(|_| turns.contains(&now)) {
                if replaces {
                    let last = turns.last() == Some(&now);
                    fs::write(&edit, if last { "guest" } else { "early" }).unwrap();
                    fs::rename(&edit, target).unwrap();
                } else if let Ok(mut file) = File::create_new(target) {
                    file.write_all(b"guest").unwrap();
                }
            }
            if Some(now) == crash {
                panic::resume_unwind(Box::new("crash"));
            }
        })));
        let result = panic::catch_unwind(panic::AssertUnwindSafe(act));
        writes::GUEST.set(None);
        if let Ok(response) = result {
            assert_eq!(response.unwrap_err().status, 422);
        }
        for path in store.leftovers().unwrap() {
            remove_tree(&path).unwrap();
        }
        (steps.get(), visible(&v))
    };

    let mut wrong = vec![];
    for (case, original, act) in [
        ("replace", "file", &write as &dyn Fn() -> Result<Response>),
        ("create", "", &write),
        ("remove", "file", &remove),
        ("remove", "folder", &remove),
        ("move", "file", &rename),
        ("move", "folder", &rename),
    ] {
        let moves = case == "move";
        let (steps, found) = run(act, original, (&[], &[], false), None);
        assert!(steps > 1, "{case} never reached a rename");
        let intact = if original.is_empty() {
            vec![]
        } else {
            vec!["old"]
        };
        if found != intact {
            wrong.push(format!("{case} {original}: {found:?}"));
        }
        for step in 0..12 {
            // A crash can leave the request applied, but a move must keep its entry.
            let (_, found) = run(act, original, (&[], &[], false), Some(step));
            let applied = match case {
                "replace" => found.contains(&"api".to_string()),
                "remove" => step == 0,
                _ => !moves,
            };
            if !applied && !found.contains(&"old".to_string()) {
                wrong.push(format!("{case} {original}, crash at {step}: {found:?}"));
            }
            // Creating a file never replaces one, so the original must survive too.
            let (_, found) = run(act, original, (&[step], &["note", "moved"], false), None);
            if !original.is_empty() && !found.contains(&"old".to_string()) {
                wrong.push(format!(
                    "{case} {original}, both names at {step}: {found:?}"
                ));
            }
            for crash in step..12 {
                let (_, found) = run(
                    act,
                    original,
                    (&[step], &["note", "moved"], false),
                    Some(crash),
                );
                if moves && !found.contains(&"old".to_string()) {
                    wrong.push(format!(
                        "{case} {original}, both names at {step}, crash at {crash}: {found:?}"
                    ));
                }
            }
            if original == "folder" {
                continue;
            }
            for again in step + 1..12 {
                let (steps, found) = run(act, original, (&[step, again], &["note"], true), None);
                if steps > again && !found.contains(&"guest".to_string()) {
                    wrong.push(format!("{case}, saves at {step} and {again}: {found:?}"));
                }
            }
            for name in ["note", "moved"] {
                for crash in std::iter::once(None).chain((step..12).map(Some)) {
                    let (steps, found) = run(act, original, (&[step], &[name], true), crash);
                    if steps > step && !found.contains(&"guest".to_string()) {
                        wrong.push(format!(
                            "{case}, save to {name} at {step}, crash at {crash:?}: {found:?}"
                        ));
                    }
                    let kept = fs::read_to_string(v.root.join("note")).ok();
                    if !moves
                        && name == "note"
                        && crash.is_none()
                        && steps > step
                        && kept.as_deref() != Some("guest")
                    {
                        wrong.push(format!("{case}, save at {step} replaced by {kept:?}"));
                    }
                }
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "{} losses:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}

#[test]
fn history_without_a_usable_list_is_copied_again_once() {
    for list in [None, Some(""), Some(r#"["/no"#), Some(r#"{"version":2}"#)] {
        let (_temp, store) = fixture();
        let v = store.create("demo", false).unwrap();
        fs::write(v.root.join("note"), "live!").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(100));
        let first = v.record("api", 0, 0, None).unwrap();
        let copy = |commit: &Value| v.snapshot(commit).unwrap().0.join("note");
        // v1.4.0 could record an old copy under the current version.
        fs::write(copy(&first), "stale").unwrap();
        let path = v.parent().join(first["id"].as_str().unwrap());
        match list {
            None => fs::remove_file(path.join("unsealed.json")).unwrap(),
            Some(list) => fs::write(path.join("unsealed.json"), list).unwrap(),
        }
        let second = v.record("api", 0, 0, None).unwrap();
        assert_eq!(fs::read(copy(&second)).unwrap(), b"live!", "{list:?}");
        let third = v.record("api", 0, 0, None).unwrap();
        let inode = |commit: &Value| fs::metadata(copy(commit)).unwrap().ino();
        assert_eq!(inode(&second), inode(&third));
    }
}

#[test]
fn a_file_with_the_same_contents_is_stored_once() {
    let (_temp, store) = fixture();
    let v = store.create("demo", false).unwrap();
    let note = v.root.join("note");
    let copy = |commit: &Value| v.snapshot(commit).unwrap().0.join("note");
    let inode = |commit: &Value| fs::metadata(copy(commit)).unwrap().ino();
    let record = || v.record("api", 0, 0, None).unwrap();
    // Too fresh to trust its version, so the next commit reads it again.
    fs::write(&note, "same").unwrap();
    let first = record();
    let second = record();
    assert_eq!(inode(&first), inode(&second));
    let list = v.parent().join(second["id"].as_str().unwrap());
    fs::remove_file(list.join("unsealed.json")).unwrap();
    let third = record();
    assert_eq!(inode(&second), inode(&third));
    // Equal size, mode and time do not make the contents equal.
    let modified = fs::metadata(&note).unwrap().modified().unwrap();
    fs::write(&note, "diff").unwrap();
    File::open(&note).unwrap().set_modified(modified).unwrap();
    let fourth = record();
    assert_eq!(fs::read(copy(&third)).unwrap(), b"same");
    assert_eq!(fs::read(copy(&fourth)).unwrap(), b"diff");
    // A copy keeps the mode it was recorded with.
    fs::set_permissions(&note, Permissions::from_mode(0o600)).unwrap();
    let fifth = record();
    assert_ne!(fs::metadata(copy(&fourth)).unwrap().mode() & 0o777, 0o600);
    assert_eq!(fs::metadata(copy(&fifth)).unwrap().mode() & 0o777, 0o600);
}

#[test]
fn history_never_links_files_from_outside_the_volume() {
    let (temp, store) = fixture();
    let v = store.create("demo", false).unwrap();
    let outside = temp.path().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("file"), "host").unwrap();
    symlink(&outside, v.root.join("folder")).unwrap();
    v.record("api", 0, 0, None).unwrap();
    // The path now names a real file that looks the same as the one behind the old link.
    fs::remove_file(v.root.join("folder")).unwrap();
    fs::create_dir(v.root.join("folder")).unwrap();
    let file = v.root.join("folder/file");
    fs::copy(outside.join("file"), &file).unwrap();
    let meta = fs::metadata(outside.join("file")).unwrap();
    File::open(&file)
        .unwrap()
        .set_modified(meta.modified().unwrap())
        .unwrap();
    let head = v.head().unwrap();
    let list = v.parent().join(head["id"].as_str().unwrap());
    save_json(&list.join("unsealed.json"), &["/folder/file"]).unwrap();
    v.record("api", 0, 0, None).unwrap();
    assert_eq!(fs::metadata(outside.join("file")).unwrap().nlink(), 1);
}
