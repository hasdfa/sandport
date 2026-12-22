use crate::{ApiError, Config, Result, docker, err, id, query, read_json, unsupported};
use axum::{
    Json,
    body::Body,
    extract::Request,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Utc};
use futures_util::StreamExt;
use rustix::fs::{Mode, OFlags, fstatvfs, mkdirat, openat};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs::{self, File, Metadata, Permissions},
    io::{self, ErrorKind, Seek, SeekFrom},
    os::{
        fd::AsRawFd,
        unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt},
    },
    path::{Path, PathBuf},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::Mutex,
};
use tokio_util::io::ReaderStream;

const MOUNT_LIMIT: usize = 32;
const FILE_LIMIT: u64 = 64 << 20;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MountRequest {
    pub volume: String,
    #[serde(default)]
    pub share: String,
    #[serde(default)]
    subdir: String,
    #[serde(default)]
    read_only: bool,
    required: Option<bool>,
    #[serde(default, rename = "ref")]
    reference: String,
}

#[derive(Default)]
pub struct Mounts {
    pub args: Vec<String>,
    pub mounts: Vec<Value>,
    pub failures: Vec<Value>,
}

pub struct Volumes {
    dir: PathBuf,
    change: Mutex<()>,
}

struct Volume {
    id: String,
    root: PathBuf,
}

fn valid_name(name: &str) -> bool {
    name != "limits"
        && name.len() <= 63
        && name
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

fn mount_safe(s: &str) -> bool {
    s.trim() == s && !s.contains([',', '"', '\0', '\n', '\r'])
}

fn relative(path: &str) -> Option<&str> {
    if path == "/" {
        return Some("");
    }
    let path = path.strip_prefix('/').unwrap_or(path);
    (path.len() < 4096
        && !path.contains('\0')
        && path.split('/').all(|s| !matches!(s, "" | "." | "..")))
    .then_some(path)
}

fn descriptor(file: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

// Each guest-controlled component is opened relative to its pinned parent without following links.
fn directory(root: &Path, path: &str, create: bool) -> io::Result<File> {
    let mut parent = File::open(root)?;
    for part in path.split_terminator('/') {
        if create
            && let Err(e) = mkdirat(&parent, part, Mode::from_raw_mode(0o755))
            && e != rustix::io::Errno::EXIST
        {
            return Err(e.into());
        }
        parent = child_dir(&parent, part.as_ref())?;
    }
    Ok(parent)
}

fn child_dir(parent: &File, name: &Path) -> io::Result<File> {
    Ok(openat(
        parent,
        name,
        OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?
    .into())
}

fn file_error(error: io::Error) -> ApiError {
    match error.kind() {
        ErrorKind::NotFound => err(404, "file_not_found", "File not found"),
        ErrorKind::AlreadyExists => err(409, "path_exists", "File already exists"),
        ErrorKind::PermissionDenied => err(403, "permission_denied", "Permission denied"),
        _ => err(400, "file_error", "Unable to access volume path"),
    }
}

fn missing() -> ApiError {
    err(404, "volume_not_found", "Volume not found")
}

impl Volumes {
    pub fn new(c: &Config) -> Result<Self> {
        let dir = c.dir.join("volumes");
        if !dir.is_absolute() || !dir.to_str().is_some_and(mount_safe) {
            return Err(err(
                500,
                "volume_storage_error",
                "Invalid Docker mount directory",
            ));
        }
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)?;
        Ok(Self {
            dir,
            change: Mutex::new(()),
        })
    }

    fn lookup(&self, name: &str) -> Result<Option<Volume>> {
        let parent = self.dir.join(name);
        let id = match fs::read_to_string(parent.join("id")) {
            Ok(id) => id,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        if !id
            .strip_prefix("vol_")
            .is_some_and(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Err(err(500, "volume_storage_error", "Invalid volume storage"));
        }
        Ok(Some(Volume {
            root: parent.join(&id),
            id,
        }))
    }

    fn create(&self, name: &str) -> Result<Volume> {
        let temp = tempfile::tempdir_in(&self.dir)?;
        fs::set_permissions(temp.path(), Permissions::from_mode(0o700))?;
        let id = format!("vol_{}", id());
        let root = temp.path().join(&id);
        fs::create_dir(&root)?;
        // The guest UID can differ from the service UID. Only the inner directory is mounted.
        fs::set_permissions(root, Permissions::from_mode(0o777))?;
        fs::write(temp.path().join("id"), &id)?;
        let parent = self.dir.join(name);
        fs::rename(temp.path(), &parent)?;
        Ok(Volume {
            root: parent.join(&id),
            id,
        })
    }

    pub fn mounts(&self, req: &BTreeMap<String, MountRequest>) -> Result<Mounts> {
        if req.len() > MOUNT_LIMIT {
            return Err(err(400, "invalid_volume", "Too many volume mounts"));
        }
        let mut out = Mounts::default();
        for (target, m) in req {
            let subdir = if m.subdir.is_empty() { "/" } else { &m.subdir };
            let invalid = || {
                err(
                    400,
                    "invalid_volume",
                    "Invalid volume mount or unsupported volume reference",
                )
            };
            let sub = relative(subdir).ok_or_else(invalid)?;
            if !valid_name(&m.volume)
                || !target.starts_with('/')
                || target == "/"
                || relative(target).is_none()
                || !mount_safe(target)
                || !mount_safe(sub)
                || !m.reference.is_empty()
                || !matches!(m.share.as_str(), "" | "private" | "node")
            {
                return Err(invalid());
            }
            let found = self.lookup(&m.volume)?;
            let code = if found.is_none() {
                "volume_not_found"
            } else {
                "not_a_directory"
            };
            let Some(v) = found.filter(|v| sub.is_empty() || v.prepare(sub, m.read_only).is_ok())
            else {
                if m.required != Some(false) {
                    return Err(err(
                        400,
                        "invalid_volume",
                        &format!("{code}: cannot mount volume {}", m.volume),
                    ));
                }
                out.failures.push(json!({
                    "mount_path": target, "volume_name": m.volume, "state": "failed", "code": code
                }));
                continue;
            };
            let root = v.root.display();
            let mut arg = if sub.is_empty() {
                format!("type=bind,src={root},target={target}")
            } else {
                // Docker resolves the subpath beneath the volume. Never pass a guest link as a host bind source.
                fs::write(self.dir.join(&m.volume).join(".docker"), [])?;
                format!(
                    "type=volume,source=sandport-{},volume-driver=local,volume-nocopy,volume-opt=type=none,volume-opt=o=bind,volume-opt=device={root},target={target},volume-subpath={sub}",
                    v.id
                )
            };
            if m.read_only {
                arg.push_str(",readonly");
            }
            out.args.extend(["--mount".into(), arg]);
            out.mounts.push(json!({
                "volume_id": v.id, "volume_name": m.volume, "mount_path": target,
                "subdir": subdir, "read_only": m.read_only, "share": m.share, "state": "mounted"
            }));
        }
        Ok(out)
    }

    pub async fn handle(&self, req: Request, busy: bool) -> Result<Response> {
        let uri = req.uri().clone();
        let tail = uri
            .path()
            .strip_prefix("/v1/volumes/")
            .ok_or_else(unsupported)?;
        let method = req.method().clone();
        if method == "GET" && tail == "limits" {
            return Ok(Json(json!({
                "node_share": true, "max_total_mounts_per_sandbox": MOUNT_LIMIT,
                "max_mounts_per_sandbox": MOUNT_LIMIT
            }))
            .into_response());
        }
        let (name, action) = tail.split_at(tail.find('/').unwrap_or(tail.len()));
        if !valid_name(name) {
            return Err(err(400, "invalid_name", "Invalid volume name"));
        }
        match (method.as_str(), action) {
            ("GET", "/files" | "/files/content" | "/files/stat")
            | ("PUT", "/files/content")
            | ("DELETE", "/files")
            | ("POST", "/files/folder") => {
                return self
                    .lookup(name)?
                    .ok_or_else(missing)?
                    .files(req, action)
                    .await;
            }
            ("GET", "" | "/health") | ("PUT" | "DELETE", "") => {}
            _ => return Err(unsupported()),
        }

        let missing_ok = query(&req).get("missing_ok").is_some_and(|v| v == "true");
        if method == "PUT" {
            let options: BTreeMap<String, Value> = read_json(req, true).await?;
            if options
                .iter()
                .any(|(k, v)| k != "sync_mode" && !(k == "type" && v == "sharedfs"))
            {
                return Err(err(
                    422,
                    "unsupported_volume_option",
                    "Only live shared filesystems are supported",
                ));
            }
        }
        let _guard = self.change.lock().await;
        let (volume, status) = match self.lookup(name)? {
            Some(v) => (v, StatusCode::OK),
            None if method == "PUT" => (self.create(name)?, StatusCode::CREATED),
            None if method == "DELETE" && missing_ok => {
                return Ok(StatusCode::NO_CONTENT.into_response());
            }
            None => return Err(missing()),
        };
        let parent = self.dir.join(name);
        if method == "DELETE" {
            if busy {
                return Err(err(409, "volume_busy", "Volume is mounted"));
            }
            if parent.join(".docker").try_exists()? {
                docker(&["volume", "rm", "-f", &format!("sandport-{}", volume.id)])
                    .await
                    .map_err(|_| {
                        err(
                            503,
                            "volume_storage_error",
                            "Unable to detach Docker volume",
                        )
                    })?;
            }
            tokio::fs::remove_dir_all(parent).await?;
            return Ok(StatusCode::NO_CONTENT.into_response());
        }
        let root = File::open(&volume.root)?;
        if action == "/health" {
            return Ok(
                Json(json!({"volume_id":volume.id,"status":"ok","reason":null})).into_response(),
            );
        }
        let storage = fstatvfs(&root).map_err(io::Error::from)?;
        let updated = DateTime::<Utc>::from(root.metadata()?.modified()?);
        let created = DateTime::<Utc>::from(fs::metadata(parent.join("id"))?.modified()?);
        let body = json!({
            "id": volume.id, "name": name, "kind": "volume", "type": "sharedfs",
            "temporary": false, "size_limit_bytes": storage.f_blocks.saturating_mul(storage.f_frsize),
            "head_commit_id": null, "last_commit_at": null, "updated_at": updated, "created_at": created
        });
        Ok((status, Json(body)).into_response())
    }
}

impl Volume {
    fn prepare(&self, sub: &str, read_only: bool) -> io::Result<()> {
        let dir = directory(&self.root, sub, true)?;
        if !read_only && dir.metadata()?.uid() == rustix::process::geteuid().as_raw() {
            dir.set_permissions(Permissions::from_mode(0o777))?;
        }
        Ok(())
    }

    async fn files(self, req: Request, action: &str) -> Result<Response> {
        let q = query(&req);
        if ["at", "mode", "mtime_ms"]
            .iter()
            .any(|k| q.contains_key(*k))
            || req.headers().contains_key(header::IF_MATCH)
        {
            return Err(unsupported());
        }
        let method = req.method().clone();
        let invalid_path = || err(400, "invalid_path", "Invalid volume path");
        if action == "/files/folder" {
            #[derive(Deserialize)]
            struct Folder {
                path: String,
            }
            let folder: Folder = read_json(req, false).await?;
            let path = relative(&folder.path)
                .filter(|p| !p.is_empty())
                .ok_or_else(invalid_path)?;
            directory(&self.root, path, true).map_err(file_error)?;
            return Ok((
                StatusCode::CREATED,
                Json(json!({"path":format!("/{path}"),"outcome":"created"})),
            )
                .into_response());
        }
        let list = method == "GET" && action == "/files";
        let raw = q
            .get("path")
            .map(String::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(if list { "/" } else { "" });
        let path = relative(raw).ok_or_else(invalid_path)?;
        let absolute = format!("/{path}");
        let recursive = q.get("recursive").is_some_and(|s| s == "true");
        if list {
            let dir = directory(&self.root, path, false).map_err(file_error)?;
            let response =
                tokio::task::spawn_blocking(move || listing(dir, &absolute, &q, recursive))
                    .await
                    .map_err(|_| err(500, "volume_storage_error", "Unable to list files"))??;
            return Ok(Json(response).into_response());
        }
        if path.is_empty() {
            if action != "/files/stat" {
                return Err(invalid_path());
            }
            return Ok(
                Json(entry("/", &fs::metadata(&self.root).map_err(file_error)?)).into_response(),
            );
        }
        let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
        if method == "PUT" {
            let overwrite = q.get("overwrite").is_some_and(|s| s == "true");
            let size = self.put(parent, name, req, overwrite).await?;
            return Ok((
                StatusCode::CREATED,
                Json(json!({"path":absolute, "size":size})),
            )
                .into_response());
        }
        let dir = directory(&self.root, parent, false).map_err(file_error)?;
        let target = descriptor(&dir).join(name);
        if method == "DELETE" {
            if fs::symlink_metadata(&target).map_err(file_error)?.is_dir() {
                if recursive {
                    // Keep the parent descriptor alive even if the request disconnects.
                    tokio::task::spawn_blocking(move || {
                        let _pin = dir;
                        fs::remove_dir_all(target)
                    })
                    .await
                    .map_err(|_| err(500, "volume_storage_error", "Unable to delete folder"))?
                    .map_err(file_error)?;
                } else {
                    fs::remove_dir(&target).map_err(file_error)?;
                }
            } else {
                fs::remove_file(&target).map_err(file_error)?;
            }
            return Ok(Json(json!({"path":absolute, "outcome":"removed"})).into_response());
        }
        if action == "/files/stat" {
            return Ok(Json(entry(
                &absolute,
                &fs::symlink_metadata(&target).map_err(file_error)?,
            ))
            .into_response());
        }
        let range = req
            .headers()
            .get(header::RANGE)
            .map(|h| h.to_str().unwrap_or_default());
        content(&dir, name, range)
    }

    async fn put(&self, parent: &str, name: &str, req: Request, overwrite: bool) -> Result<u64> {
        let too_large = || err(413, "payload_too_large", "Maximum file size is 64 MiB");
        if req
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|h| h.to_str().ok()?.parse::<u64>().ok())
            .is_some_and(|n| n > FILE_LIMIT)
        {
            return Err(too_large());
        }
        // Keep the staging file outside guest control until publication into a pinned directory.
        let temp = tempfile::NamedTempFile::new_in(self.root.parent().unwrap())?;
        let mut writer = tokio::fs::File::from_std(temp.reopen()?);
        let mut body = req.into_body().into_data_stream();
        let mut size = 0;
        while let Some(chunk) = body.next().await {
            let chunk = chunk.map_err(|_| err(400, "upload_error", "Unable to read upload"))?;
            size += chunk.len() as u64;
            if size > FILE_LIMIT {
                return Err(too_large());
            }
            writer.write_all(&chunk).await?;
        }
        writer.flush().await?;
        temp.as_file()
            .set_permissions(Permissions::from_mode(0o666))?;
        let dir = directory(&self.root, parent, true).map_err(file_error)?;
        let dest = descriptor(&dir).join(name);
        if overwrite {
            fs::rename(temp.path(), dest).map_err(file_error)?;
        } else {
            fs::hard_link(temp.path(), dest).map_err(file_error)?;
        }
        Ok(size)
    }
}

fn entry(path: &str, meta: &Metadata) -> Value {
    let kind = if meta.is_file() {
        "file"
    } else if meta.is_dir() {
        "dir"
    } else if meta.is_symlink() {
        "symlink"
    } else {
        "other"
    };
    json!({
        "path": path, "type": kind, "size": meta.len(), "mode": meta.mode() & 0o777,
        "mtime": meta.mtime().saturating_mul(1000).saturating_add(meta.mtime_nsec() / 1_000_000)
    })
}

fn listing(
    dir: File,
    path: &str,
    query: &HashMap<String, String>,
    recursive: bool,
) -> Result<Value> {
    let limit = query
        .get("limit")
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|n| (1..=10000).contains(n))
        .unwrap_or(10000);
    let cursor = query
        .get("cursor")
        .and_then(|c| {
            c.strip_prefix(path.trim_end_matches('/'))?
                .strip_prefix('/')
        })
        .unwrap_or_default();
    let mut entries = Vec::new();
    let mut stack = vec![(
        dir,
        path.trim_end_matches('/').to_owned(),
        cursor,
        BTreeSet::new(),
    )];
    while let Some((parent, prefix, after, mut names)) = stack.pop() {
        let (start, rest) = after.split_once('/').unwrap_or((after, ""));
        if names.is_empty() {
            // Retain at most one page of sorted names plus a possible cursor directory and lookahead.
            for item in fs::read_dir(descriptor(&parent)).map_err(file_error)? {
                let name = item
                    .map_err(file_error)?
                    .file_name()
                    .into_string()
                    .map_err(|_| err(400, "invalid_path", "Invalid UTF-8 filename"))?;
                if name.as_str() >= start {
                    names.insert(name);
                    if names.len() > limit + 2 - entries.len() {
                        names.pop_last();
                    }
                }
            }
        }
        while let Some(name) = names.pop_first() {
            let path = format!("{prefix}/{name}");
            if path.len() > 4096 {
                return Err(err(400, "invalid_path", "Volume path is too long"));
            }
            let meta = fs::symlink_metadata(descriptor(&parent).join(&name)).map_err(file_error)?;
            if name != start {
                if entries.len() == limit {
                    let next = entries.last().and_then(|v: &Value| v.get("path"));
                    return Ok(json!({"entries": entries, "next_cursor":next}));
                }
                entries.push(entry(&path, &meta));
            }
            if recursive && meta.is_dir() {
                let child = child_dir(&parent, name.as_ref()).map_err(file_error)?;
                if !names.is_empty() {
                    stack.push((parent, prefix, after, names));
                }
                stack.push((
                    child,
                    path,
                    if name == start { rest } else { "" },
                    BTreeSet::new(),
                ));
                break;
            }
        }
    }
    Ok(json!({"entries": entries, "next_cursor":null}))
}

fn interval(range: &str, len: u64) -> Option<(u64, u64)> {
    let (a, b) = range.strip_prefix("bytes=")?.split_once('-')?;
    let start = if a.is_empty() {
        len.saturating_sub(b.parse().ok()?)
    } else {
        a.parse().ok()?
    };
    let end = if a.is_empty() || b.is_empty() {
        len
    } else {
        b.parse::<u64>().ok()?.saturating_add(1).min(len)
    };
    (start < end).then_some((start, end))
}

fn content(parent: &File, name: &str, range: Option<&str>) -> Result<Response> {
    // O_PATH permits checking the exact inode before opening anything for I/O, including devices.
    let fd = File::from(
        openat(
            parent,
            name,
            OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|e| file_error(e.into()))?,
    );
    let info = fd.metadata()?;
    if !info.is_file() {
        return Err(err(400, "invalid_file", "Expected a regular file"));
    }
    let len = info.len();
    let mut builder = Response::builder()
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::ACCEPT_RANGES, "bytes")
        .header(
            header::LAST_MODIFIED,
            DateTime::<Utc>::from(info.modified()?)
                .format("%a, %d %b %Y %H:%M:%S GMT")
                .to_string(),
        );
    let (start, end) = if let Some(raw) = range {
        let Some((a, b)) = interval(raw, len) else {
            return Ok((
                StatusCode::RANGE_NOT_SATISFIABLE,
                [(header::CONTENT_RANGE, format!("bytes */{len}"))],
            )
                .into_response());
        };
        builder = builder
            .status(StatusCode::PARTIAL_CONTENT)
            .header(header::CONTENT_RANGE, format!("bytes {a}-{}/{len}", b - 1));
        (a, b)
    } else {
        (0, len)
    };
    let mut file = File::open(descriptor(&fd)).map_err(file_error)?;
    file.seek(SeekFrom::Start(start))?;
    let stream = ReaderStream::new(tokio::fs::File::from_std(file).take(end - start));
    builder
        .header(header::CONTENT_LENGTH, end - start)
        .body(Body::from_stream(stream))
        .map_err(|_| err(500, "volume_storage_error", "Unable to read volume file"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;
    use std::os::unix::fs::symlink;

    fn fixture() -> (tempfile::TempDir, Volumes) {
        let dir = tempfile::tempdir().unwrap();
        let store = Volumes {
            dir: dir.path().to_path_buf(),
            change: Mutex::new(()),
        };
        (dir, store)
    }

    fn request(method: &str, suffix: &str, data: &'static str) -> Request {
        Request::builder()
            .method(method)
            .uri(format!("/v1/volumes/demo{suffix}"))
            .body(Body::from(data))
            .unwrap()
    }

    async fn call(store: &Volumes, req: Request, status: u16) -> String {
        let response = store.handle(req, false).await.into_response();
        assert_eq!(response.status(), status);
        let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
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
        let volume = store.create("demo").unwrap();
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
        let volume = store.create("demo").unwrap();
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
            let req =
                serde_json::from_value(json!({"/drive":{"volume":"demo","subdir":bad}})).unwrap();
            assert!(store.mounts(&req).is_err());
        }
        let req = serde_json::from_value(json!({
            "/drive":{"volume":"demo", "subdir":"/user/me", "read_only":true, "share":"node"},
            "/other":{"volume":"missing","required":false}
        }))
        .unwrap();
        let mounts = store.mounts(&req).unwrap();
        assert_eq!(mounts.mounts.len(), 1);
        assert_eq!(mounts.failures[0]["code"], "volume_not_found");
        assert!(mounts.args[1].ends_with("volume-subpath=user/me,readonly"));
    }
}
