mod history;
mod upload;
mod writes;

use crate::{
    ApiError, Config, Result, backend::cleaner, body_error, docker, err, id, local::remove_tree,
    query, read_json, save_json, unsupported,
};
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
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs::{self, File, Metadata, Permissions},
    io::{self, ErrorKind, Seek, SeekFrom, Write},
    mem::ManuallyDrop,
    os::{
        fd::AsRawFd,
        unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Weak},
    time::Duration,
};
use tempfile::NamedTempFile;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::{
        Mutex, Semaphore,
        mpsc::{UnboundedSender, unbounded_channel},
    },
};
use tokio_util::io::ReaderStream;

pub(crate) const MOUNT_LIMIT: usize = 32;
const FILE_LIMIT: u64 = 64 << 20;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MountRequest {
    pub volume: String,
    #[serde(default)]
    pub share: String,
    #[serde(default)]
    pub(crate) subdir: String,
    #[serde(default)]
    pub(crate) read_only: bool,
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

#[derive(Clone)]
pub struct Volumes {
    dir: PathBuf,
    locks: Arc<std::sync::Mutex<HashMap<String, Weak<Mutex<()>>>>>,
    transfers: Arc<Semaphore>,
    quota: u64,
}

// Remove what a crash, a guest that kept writing or a guest with another UID left behind.
static REAPER: LazyLock<UnboundedSender<PathBuf>> = LazyLock::new(|| {
    let (sender, mut paths) = unbounded_channel();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    std::thread::spawn(move || {
        runtime.block_on(async {
            cleaner::remove_leftovers().await;
            while let Some(path) = paths.recv().await {
                tokio::spawn(collect(path, cleaner::empty));
            }
        });
    });
    sender
});

// `empty` deletes the contents of a folder as root. It returns false if some are left.
async fn collect(path: PathBuf, empty: impl AsyncFn(&Path) -> std::result::Result<bool, String>) {
    const RETRY: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 60 });
    // Waiting folders take turns, so that a large one cannot hold up the others.
    static TURNS: Semaphore = Semaphore::const_new(2);
    let mut failures = 0;
    loop {
        let turn = TURNS.acquire().await;
        let target = path.clone();
        let removed = tokio::task::spawn_blocking(move || {
            if target.is_dir() {
                remove_tree(&target)
            } else {
                fs::remove_file(&target)
            }
        })
        .await
        .unwrap_or_else(|e| Err(e.into()));
        match removed.map_err(|e| e.kind()) {
            Ok(()) | Err(ErrorKind::NotFound) => return,
            Err(ErrorKind::DirectoryNotEmpty) => failures = 0,
            Err(ErrorKind::PermissionDenied) if path.is_dir() => {
                let result = match empty(&path).await {
                    Ok(true) => match fs::remove_dir(&path) {
                        Err(e) if e.kind() != ErrorKind::NotFound => Err(e.to_string()),
                        _ => return,
                    },
                    result => result.map(drop),
                };
                if let Err(reason) = result {
                    failures += 1;
                    let event = json!({"event":"cleanup_failed","path":path,"reason":reason});
                    eprintln!("{event}");
                } else {
                    failures = 0;
                }
            }
            Err(_) => {
                eprintln!("Unable to remove interrupted volume work");
                return;
            }
        }
        drop(turn);
        tokio::time::sleep(RETRY * (1 << failures.min(6))).await;
    }
}

fn discard(path: &Path) -> io::Result<()> {
    let Err(e) = remove_tree(path) else {
        return Ok(());
    };
    let retry = match e.kind() {
        ErrorKind::DirectoryNotEmpty => true,
        ErrorKind::PermissionDenied => cleaner::available(),
        _ => false,
    };
    if !retry {
        return Err(e);
    }
    let _ = REAPER.send(path.to_owned());
    Ok(())
}

/// Delete a sandbox's folder. Files of another user go to the reaper, under a name that startup
/// finds, so that they cannot keep the sandbox's record.
pub(crate) fn remove_folder(path: &Path) -> io::Result<()> {
    match remove_tree(path) {
        Err(e) if e.kind() == ErrorKind::PermissionDenied && cleaner::available() => {
            let parent = path.parent().ok_or(ErrorKind::InvalidInput)?;
            let trash = parent.join(format!(".tmp{}", id()));
            fs::rename(path, &trash)?;
            let _ = REAPER.send(trash);
            File::open(parent)?.sync_all()
        }
        result => result,
    }
}

// tempfile deletes recursively, and a guest's nesting depth would overflow the stack.
struct Scratch(PathBuf);

impl Scratch {
    fn new(parent: &Path) -> io::Result<Self> {
        Ok(Self(tempfile::tempdir_in(parent)?.keep()))
    }
    fn path(&self) -> &Path {
        &self.0
    }
    // Remove it now and report failures. Dropping it afterwards would try a second time.
    fn close(self) -> io::Result<()> {
        discard(&ManuallyDrop::new(self).0)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = discard(&self.0);
    }
}

struct Volume {
    id: String,
    root: PathBuf,
    block: bool,
    quota: u64,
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
        && path
            .split('/')
            .all(|s| s.len() <= 255 && !matches!(s, "" | "." | "..")))
    .then_some(path)
}

pub(crate) fn descriptor(file: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

// Each guest-controlled component is opened relative to its pinned parent without following links.
pub(crate) fn directory(root: &Path, path: &str, create: bool) -> io::Result<File> {
    let path = if path.is_empty() {
        path
    } else {
        relative(path).ok_or_else(|| io::Error::from(ErrorKind::InvalidInput))?
    };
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
        let volumes = Self {
            dir,
            locks: Arc::default(),
            transfers: Arc::new(Semaphore::new(16)),
            quota: c.volume_quota,
        };
        // Start the thread now, where a failure to do so stops the server at once.
        LazyLock::force(&REAPER);
        for path in volumes.leftovers()? {
            let _ = REAPER.send(path);
        }
        // Folders of deleted sandboxes. The PostgreSQL store creates the parent on demand.
        for entry in fs::read_dir(c.dir.join("boxes")).into_iter().flatten() {
            let entry = entry?;
            if entry.file_name().as_encoded_bytes().starts_with(b".tmp") {
                let _ = REAPER.send(entry.path());
            }
        }
        Ok(volumes)
    }

    // Only a crash leaves staging and unpublished snapshots behind. Collect them before serving.
    fn leftovers(&self) -> Result<Vec<PathBuf>> {
        let mut lost = Vec::new();
        for entry in fs::read_dir(&self.dir)? {
            let path = entry?.path();
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            if name.starts_with(".tmp") {
                lost.push(path);
                continue;
            }
            let Ok(Some(volume)) = self.lookup(&name) else {
                continue;
            };
            let (Ok(history), Ok(children)) = (volume.history(), fs::read_dir(&path)) else {
                continue;
            };
            for child in children.flatten() {
                let name = child.file_name().to_string_lossy().into_owned();
                let unpublished = name.starts_with("cmt_")
                    && !history.is_empty()
                    && history.iter().all(|c| c["id"] != name);
                if unpublished || name.starts_with(".tmp") {
                    lost.push(child.path());
                }
            }
        }
        Ok(lost)
    }

    async fn lock(&self, name: &str) -> tokio::sync::OwnedMutexGuard<()> {
        // One lock per name. A long commit must not block volumes of other tenants.
        let lock = {
            let mut locks = self.locks.lock().unwrap();
            let lock = locks.get(name).and_then(Weak::upgrade).unwrap_or_default();
            locks.retain(|_, lock| lock.strong_count() > 0);
            locks.insert(name.to_owned(), Arc::downgrade(&lock));
            lock
        };
        lock.lock_owned().await
    }

    pub async fn live_path(&self, req: &MountRequest) -> Result<PathBuf> {
        if !valid_name(&req.volume) {
            return Err(missing());
        }
        let _lock = self.lock(&req.volume).await;
        let v = self.lookup(&req.volume)?.ok_or_else(missing)?;
        if v.block && req.share == "node" {
            return Err(private_only());
        }
        Ok(v.root)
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
            block: parent.join("block").try_exists()?,
            quota: self.quota,
            id,
        }))
    }

    fn create(&self, name: &str, block: bool) -> Result<Volume> {
        let temp = tempfile::tempdir_in(&self.dir)?;
        fs::set_permissions(temp.path(), Permissions::from_mode(0o700))?;
        let id = format!("vol_{}", id());
        let root = temp.path().join(&id);
        fs::create_dir(&root)?;
        // The guest UID can differ from the service UID. Only the inner directory is mounted.
        fs::set_permissions(&root, Permissions::from_mode(0o777))?;
        let save = |name: &str, data: &[u8]| {
            let mut file = File::create_new(temp.path().join(name))?;
            file.write_all(data)?;
            file.sync_all()
        };
        save("id", id.as_bytes())?;
        if block {
            save("block", &[])?;
        }
        let mut volume = Volume {
            id,
            root,
            block,
            quota: self.quota,
        };
        volume.record("init", 0, 0, None)?;
        let parent = self.dir.join(name);
        fs::rename(temp.path(), &parent)?;
        File::open(&self.dir)?.sync_all()?;
        volume.root = parent.join(&volume.id);
        Ok(volume)
    }

    pub async fn mounts(&self, req: &BTreeMap<String, MountRequest>) -> Result<Mounts> {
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
                || target == "/.sandport"
                || target.starts_with("/.sandport/")
                || relative(target).is_none()
                || !mount_safe(target)
                || !mount_safe(sub)
                || !m.reference.is_empty()
                || !matches!(m.share.as_str(), "" | "private" | "node")
            {
                return Err(invalid());
            }
            let _lock = self.lock(&m.volume).await;
            let found = self.lookup(&m.volume)?;
            if found.as_ref().is_some_and(|v| v.block) && m.share == "node" {
                return Err(private_only());
            }
            if out.mounts.iter().any(|other| {
                other["volume_name"] == m.volume && (other["share"] != "node" || m.share != "node")
            }) {
                return Err(err(409, "volume_busy", "Volume already mounted"));
            }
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

    async fn list(&self, q: HashMap<String, String>) -> Result<Response> {
        let number = |key: &str, default| {
            q.get(key)
                .map_or(Ok(default), |s| s.parse::<usize>().map_err(|_| invalid()))
        };
        let limit = number("limit", 50)?;
        let offset = number("offset", 0)?;
        let paginated = q.get("paginated").is_some_and(|s| s == "true");
        let before = q.get("before").cloned().unwrap_or_default();
        if !(1..=200).contains(&limit)
            || (!before.is_empty() && (!valid_name(&before) || paginated || offset != 0))
        {
            return Err(invalid());
        }

        let dir = self.dir.clone();
        let end = offset.saturating_add(limit);
        let (names, total) = tokio::task::spawn_blocking(move || -> Result<_> {
            let mut names = BTreeSet::new();
            let mut total = 0;
            for entry in fs::read_dir(dir)? {
                let entry = entry?;
                let Ok(name) = entry.file_name().into_string() else {
                    continue;
                };
                if name <= before || !valid_name(&name) || !entry.file_type()?.is_dir() {
                    continue;
                }
                match fs::symlink_metadata(entry.path().join("id")) {
                    Ok(meta) if meta.is_file() => (),
                    Ok(_) => continue,
                    Err(e) if e.kind() == ErrorKind::NotFound => continue,
                    Err(e) => return Err(e.into()),
                }
                total += 1;
                names.insert(name);
                if names.len() > end {
                    names.pop_last();
                }
            }
            Ok((names, total))
        })
        .await
        .map_err(|_| storage_error())??;
        let more = total > end;
        let cursor = more.then(|| names.last().cloned()).flatten();
        let mut rows = Vec::new();
        for name in names.into_iter().skip(offset) {
            let store = self.clone();
            // Do not lock. One busy volume would hold up the whole list.
            let row = tokio::task::spawn_blocking(move || {
                let Some(volume) = store.lookup(&name)? else {
                    return Ok(None);
                };
                let row = volume.summary(&name);
                if row.is_err() && store.lookup(&name)?.is_none_or(|v| v.id != volume.id) {
                    return Ok(None);
                }
                row.map(Some)
            })
            .await
            .map_err(|_| storage_error())??;
            if let Some(row) = row {
                rows.push(row);
            }
        }
        if paginated {
            Ok(Json(
                json!({"rows":rows,"limit":limit,"offset":offset,"total":total,"has_more":more}),
            )
            .into_response())
        } else {
            Ok(Json(json!({"volumes":rows,"next_cursor":cursor})).into_response())
        }
    }

    pub async fn handle(&self, req: Request, busy: bool) -> Result<Response> {
        let path = req
            .uri()
            .path()
            .strip_prefix("/v1/volumes")
            .ok_or_else(unsupported)?;
        let method = req.method().as_str().to_string();
        if method == "GET" && path.is_empty() {
            return self.list(query(&req)).await;
        }
        let create = method == "POST" && path.is_empty();
        let tail = path.strip_prefix('/').unwrap_or_default();
        if method == "GET" && tail == "limits" {
            let mut limits = json!({"node_share":true, "max_total_mounts_per_sandbox":MOUNT_LIMIT,
                "max_mounts_per_sandbox":MOUNT_LIMIT, "max_file_bytes":upload::MAX_BYTES,
                "single_put_max_bytes":FILE_LIMIT});
            if self.quota > 0 {
                limits["max_bytes_per_volume"] = self.quota.into();
            }
            return Ok(Json(limits).into_response());
        }
        let (name, action) = tail.split_at(tail.find('/').unwrap_or(tail.len()));
        let mut name = name.to_owned();
        let action = action.to_owned();
        let q = query(&req);
        let headers = req.headers().clone();
        // Pin mutations to the volume identity even if the name is reused during a slow upload.
        let original = if !action.is_empty() && method != "GET" {
            if !valid_name(&name) {
                return Err(invalid());
            }
            let _guard = self.lock(&name).await;
            Some(self.lookup(&name)?.ok_or_else(missing)?.id)
        } else {
            None
        };
        let mut permit = None;
        let mut file = None;
        let body = if method == "PUT"
            && (action == "/files/content" || action.starts_with("/files/upload/"))
        {
            let limit = if action == "/files/content" {
                FILE_LIMIT
            } else {
                upload::BLOCK
            };
            let Ok(ticket) = self.transfers.clone().try_acquire_owned() else {
                return Ok(transfer_refused());
            };
            permit = Some(ticket);
            file = Some(writes::stage(req, &self.dir, limit).await?);
            Value::Null
        } else if matches!(method.as_str(), "POST" | "PUT") {
            read_json(req, action.is_empty() || action.ends_with("/commit")).await?
        } else {
            Value::Null
        };
        if create {
            name = body["name"].as_str().unwrap_or_default().into();
        }
        if !valid_name(&name) {
            return Err(err(400, "invalid_name", "Invalid volume name"));
        }
        let lock = self.lock(&name).await;
        let found = self.lookup(&name)?;
        if original.is_some_and(|id| found.as_ref().is_none_or(|v| v.id != id)) {
            return Err(missing());
        }
        if method == "DELETE" && action.is_empty() {
            if found.is_none() && q.get("missing_ok").is_some_and(|s| s == "true") {
                return Ok(StatusCode::NO_CONTENT.into_response());
            }
            let volume = found.ok_or_else(missing)?;
            if busy {
                return Err(mounted());
            }
            if volume.parent().join(".docker").try_exists()? {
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
            let dir = self.dir.clone();
            tokio::task::spawn_blocking(move || {
                // Remove the name first. Collecting the files can be interrupted.
                let trash = Scratch::new(&dir)?;
                fs::rename(volume.parent(), trash.path().join("deleted"))?;
                File::open(&dir)?.sync_all()?;
                // The name is free. Its next volume must not wait for these files.
                drop(lock);
                trash.close()
            })
            .await
            .map_err(|_| storage_error())??;
            return Ok(StatusCode::NO_CONTENT.into_response());
        }
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            // Keep the lock in the worker if a client disconnects mid-commit.
            let _guard = (lock, permit);
            if action.is_empty() && (method == "PUT" || create) {
                let opts: Open = serde_json::from_value(body)?;
                if opts.region.as_deref().is_some_and(|r| r != "local")
                    || opts.temporary
                    || (!create && (opts.name.is_some() || opts.if_exists.is_some()))
                {
                    return Err(err(
                        422,
                        "unsupported_volume_option",
                        "Only persistent local volumes are supported",
                    ));
                }
                if !matches!(opts.if_exists.as_deref(), None | Some("open" | "error")) {
                    return Err(invalid());
                }
                let block = match (opts.kind.as_deref(), opts.sync_mode.as_deref()) {
                    (Some("block"), None) | (None, Some("git")) => true,
                    (Some("sharedfs"), None) | (None, None | Some("drive")) => false,
                    _ => return Err(invalid()),
                };
                let (volume, status) = match found {
                    Some(_) if create && opts.if_exists.as_deref() != Some("open") => {
                        return Err(err(409, "volume_exists", "Volume already exists"));
                    }
                    Some(v) if opts.kind.is_some() && v.block != block => {
                        return Err(err(
                            409,
                            "volume_type_mismatch",
                            "Volume type cannot be changed",
                        ));
                    }
                    Some(v) => (v, StatusCode::OK),
                    None => (store.create(&name, block)?, StatusCode::CREATED),
                };
                return Ok((status, Json(volume.info(&name, false)?)).into_response());
            }
            let v = found.ok_or_else(missing)?;
            let method = method.as_str();
            let action = action.as_str();
            if method != "GET" && q.contains_key("at") {
                return Err(invalid());
            }
            if headers.contains_key(header::IF_MATCH)
                && !(method == "PUT" && action == "/files/content")
            {
                return Err(unsupported());
            }
            match (method, action) {
                ("GET", "") => Ok(Json(v.info(&name, false)?).into_response()),
                ("GET", "/health") => {
                    Ok(Json(json!({"volume_id":v.id,"status":"ok","reason":null})).into_response())
                }
                ("GET", "/usage") => Ok(Json(v.info(&name, true)?).into_response()),
                ("GET", "/files" | "/files/stat" | "/files/content" | "/files/usage") => {
                    v.read(action, &q, &headers)
                }
                ("GET", "/commits") => v.commits(&q),
                ("GET", path) if path.starts_with("/commits/") => {
                    Ok(Json(v.commit_info(&path[9..])?).into_response())
                }
                ("POST", "/restore") if busy => Err(mounted()),
                ("POST", "/restore") => v.restore(body),
                _ if action == "/files/upload" || action.starts_with("/files/upload/") => {
                    v.upload(method, action, body, file, &headers)
                }
                ("PUT", "/files/content") => v.write_file(&q, &headers, file.unwrap()),
                ("DELETE", "/files") => v.remove(&q),
                ("POST", "/files/folder") => v.folder(body),
                ("POST", "/files/move") => v.move_file(body),
                _ => Err(unsupported()),
            }
        })
        .await
        .map_err(|_| storage_error())?
        .or_else(|e| match e.code {
            "transfer_limit_exceeded" => Ok(transfer_refused()),
            "quota_exceeded" => Ok((
                StatusCode::FORBIDDEN,
                Json(json!({"code":e.code,"error":e.message,"limit":"bytes","max":self.quota})),
            )
                .into_response()),
            _ => Err(e),
        })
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

    fn parent(&self) -> &Path {
        self.root.parent().unwrap()
    }

    fn read(
        &self,
        action: &str,
        q: &HashMap<String, String>,
        headers: &axum::http::HeaderMap,
    ) -> Result<Response> {
        let at = q.get("at").filter(|s| *s != "head");
        let commit = match at {
            Some(id) => self.commit_info(id)?,
            None => self.head()?,
        };
        let (root, versions) = if at.is_some() {
            self.snapshot(&commit)?
        } else {
            (self.root.clone(), HashMap::new())
        };
        let list = action == "/files";
        let path =
            relative(
                q.get("path")
                    .map(String::as_str)
                    .unwrap_or(if list { "/" } else { "" }),
            )
            .ok_or_else(invalid_path)?;
        let full = format!("/{path}");
        if list {
            let dir = directory(&root, path, false).map_err(file_error)?;
            let mut result = listing(
                dir,
                &full,
                q,
                q.get("recursive").is_some_and(|s| s == "true"),
            )?;
            result["commit_id"] = commit["id"].clone();
            if let Some(rows) = result["entries"].as_array_mut() {
                for row in rows {
                    if let Some(version) = versions.get(row["path"].as_str().unwrap_or_default()) {
                        row["version"] = version.clone().into();
                    }
                }
            }
            return Ok(Json(result).into_response());
        }
        if action == "/files/usage" {
            return Ok(
                Json(history::usage(&root, path, &commit["id"], self.quota)?).into_response(),
            );
        }
        let (parent, name) = split(path);
        let dir = directory(&root, parent, false).map_err(file_error)?;
        let version = versions.get(&full);
        if action == "/files/stat" {
            let meta = fs::symlink_metadata(descriptor(&dir).join(name)).map_err(file_error)?;
            let mut row = entry(&full, &meta);
            if let Some(version) = version {
                row["version"] = version.clone().into();
            }
            row["commit_id"] = commit["id"].clone();
            if q.get("include").is_some_and(|v| v == "usage") {
                row["usage"] = history::usage(&root, path, &commit["id"], self.quota)?;
            }
            return Ok(Json(row).into_response());
        }
        if path.is_empty() {
            return Err(invalid_path());
        }
        let range = headers
            .get(header::RANGE)
            .map(|h| h.to_str().unwrap_or_default());
        content(&dir, name, range, version.map(String::as_str))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Open {
    name: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    temporary: bool,
    if_exists: Option<String>,
    sync_mode: Option<String>,
    region: Option<String>,
}

fn transfer_refused() -> Response {
    (
        StatusCode::TOO_MANY_REQUESTS,
        [(header::RETRY_AFTER, "1")],
        Json(json!({"code":"transfer_limit_exceeded","error":"Too many pending uploads"})),
    )
        .into_response()
}

fn invalid() -> ApiError {
    err(400, "invalid_request", "Invalid volume request")
}
fn invalid_path() -> ApiError {
    err(400, "invalid_path", "Invalid volume path")
}
fn mounted() -> ApiError {
    err(409, "volume_busy", "Volume is mounted")
}
fn private_only() -> ApiError {
    err(
        409,
        "private_volume",
        "Block workspaces require a private mount",
    )
}
fn storage_error() -> ApiError {
    err(500, "volume_storage_error", "Unable to access volume state")
}
fn split(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}
fn file_path(path: &str) -> Result<&str> {
    relative(path)
        .filter(|s| !s.is_empty())
        .ok_or_else(invalid_path)
}
fn version(meta: &Metadata) -> String {
    let mut sha = Sha256::new();
    for n in [
        meta.dev(),
        meta.ino(),
        meta.len(),
        meta.ctime() as u64,
        meta.ctime_nsec() as u64,
        meta.mtime() as u64,
        meta.mtime_nsec() as u64,
    ] {
        sha.update(n.to_le_bytes());
    }
    hex::encode(sha.finalize())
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
        "version": meta.is_file().then(||version(meta)), "uid":meta.uid(), "gid":meta.gid(),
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
    // Names a guest deletes meanwhile still count toward the page, which bounds the names we keep.
    let (mut used, mut last) = (0, String::new());
    let base = path.trim_end_matches('/');
    let mut stack = vec![(base.to_owned(), cursor, BTreeSet::new())];
    while let Some((prefix, after, mut names)) = stack.pop() {
        // Reopen each level. A guest can nest more folders than the process may hold open.
        let level = prefix[base.len()..].trim_start_matches('/');
        let parent = match directory(&descriptor(&dir), level, false) {
            Err(e) if e.kind() == ErrorKind::NotFound && !level.is_empty() => continue,
            parent => parent.map_err(file_error)?,
        };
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
                    if names.len() > limit + 2 - used {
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
            if name != start {
                if used == limit {
                    return Ok(json!({"entries": entries, "next_cursor":last}));
                }
                used += 1;
                last.clone_from(&path);
            }
            let meta = match fs::symlink_metadata(descriptor(&parent).join(&name)) {
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                meta => meta.map_err(file_error)?,
            };
            if name != start {
                entries.push(entry(&path, &meta));
            }
            if recursive && meta.is_dir() {
                if !names.is_empty() {
                    stack.push((prefix, after, names));
                }
                stack.push((path, if name == start { rest } else { "" }, BTreeSet::new()));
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

fn content(
    parent: &File,
    name: &str,
    range: Option<&str>,
    stamp: Option<&str>,
) -> Result<Response> {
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
            header::ETAG,
            format!(
                "\"{}\"",
                stamp.map(str::to_string).unwrap_or_else(|| version(&info))
            ),
        )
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
mod tests;
