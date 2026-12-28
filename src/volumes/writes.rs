use super::*;
use axum::http::HeaderMap;
use rustix::fs::{CWD, RenameFlags, renameat_with};
use std::time::{Duration, UNIX_EPOCH};

// A 64 MiB file needs about 300 kbit/s to arrive in time.
const DEADLINE: Duration = Duration::from_secs(1800);

// An upload holds one of the server's few transfer slots, so a trickle must end too.
pub(super) async fn stage(req: Request, dir: &Path, limit: u64) -> Result<NamedTempFile> {
    tokio::time::timeout(DEADLINE, receive(req, dir, limit))
        .await
        .unwrap_or_else(|_| Err(err(408, "request_timeout", "Upload deadline exceeded")))
}

async fn receive(req: Request, dir: &Path, limit: u64) -> Result<NamedTempFile> {
    let too_large = || {
        err(
            413,
            "payload_too_large",
            "Volume upload exceeds the request size limit",
        )
    };
    if req
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|h| h.to_str().ok()?.parse::<u64>().ok())
        .is_some_and(|n| n > limit)
    {
        return Err(too_large());
    }
    let temp = NamedTempFile::new_in(dir)?;
    let mut dst = tokio::fs::File::from_std(temp.reopen()?);
    let mut body = req.into_body().into_data_stream();
    let mut size = 0;
    while let Some(bytes) = body.next().await {
        let bytes =
            bytes.map_err(|e| body_error(e, err(400, "upload_error", "Unable to read upload")))?;
        size += bytes.len() as u64;
        if size > limit {
            return Err(too_large());
        }
        dst.write_all(&bytes).await?;
    }
    dst.flush().await?;
    Ok(temp)
}

pub(super) fn attributes(file: &File, mode: Option<u32>, mtime: Option<u64>) -> Result<()> {
    let mode = mode.unwrap_or(0o666);
    if mode == 0 || mode > 0o777 {
        return Err(invalid());
    }
    file.set_permissions(Permissions::from_mode(mode))?;
    if let Some(ms) = mtime {
        file.set_modified(
            UNIX_EPOCH
                .checked_add(Duration::from_millis(ms))
                .ok_or_else(invalid)?,
        )
        .map_err(file_error)?;
    }
    Ok(())
}

pub(super) fn result(commit: &Value) -> Value {
    json!({"commit_id":commit["id"],"head_commit_id":commit["id"],"outcome":"fast","overwritten":[],"skipped":[]})
}

pub(super) fn metadata(root: &Path, path: &str) -> Result<Option<Metadata>> {
    let (parent, name) = split(path);
    match directory(root, parent, false)
        .and_then(|dir| fs::symlink_metadata(descriptor(&dir).join(name)))
    {
        Ok(meta) => Ok(Some(meta)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(file_error(e)),
    }
}

fn matches_version(headers: &HeaderMap, meta: Option<&Metadata>) -> Result<()> {
    if let Some(condition) = headers.get(header::IF_MATCH) {
        let raw = condition.to_str().map_err(|_| invalid())?;
        let matched = meta.filter(|m| m.is_file()).is_some_and(|m| {
            let etag = version(m);
            raw.trim() == "*"
                || raw.split(',').map(str::trim).any(|s| {
                    s == etag
                        || s.strip_prefix('"').and_then(|s| s.strip_suffix('"')) == Some(&etag)
                })
        });
        if !matched {
            return Err(stale());
        }
    }
    Ok(())
}

fn stale() -> ApiError {
    err(412, "file_changed", "The file version no longer matches")
}

fn exists() -> ApiError {
    err(409, "path_exists", "File or folder already exists")
}

pub(super) fn check_target(root: &Path, path: &str, overwrite: bool) -> Result<u64> {
    let Some(meta) = metadata(root, path)? else {
        return Ok(0);
    };
    if !overwrite || meta.is_dir() {
        return Err(exists());
    }
    Ok(if meta.is_file() { meta.len() } else { 0 })
}

// Any change but a rename, which updates only the ctime.
fn same(a: &Metadata, b: &Metadata) -> bool {
    (a.dev(), a.ino(), a.len()) == (b.dev(), b.ino(), b.len())
        && (a.mtime(), a.mtime_nsec()) == (b.mtime(), b.mtime_nsec())
}

#[cfg(test)]
thread_local! {
    // Lets a test act as the guest before and after each rename of a rollback.
    pub(super) static GUEST: std::cell::RefCell<Option<Box<dyn FnMut()>>> = const {
        std::cell::RefCell::new(None)
    };
}

#[cfg(test)]
fn guest_turn() {
    GUEST.with_borrow_mut(|act| act.iter_mut().for_each(|act| act()));
}

fn rename_with(from: &Path, to: &Path, flags: RenameFlags) -> io::Result<()> {
    #[cfg(test)]
    guest_turn();
    let renamed = renameat_with(CWD, from, CWD, to, flags);
    #[cfg(test)]
    guest_turn();
    Ok(renamed?)
}

// Startup deletes staging, so staging must never hold the only copy of something that a guest
// saved. Work under a free name in the same folder until it is clear whose file it is.
fn spare(target: &Path) -> PathBuf {
    target.with_file_name(format!(".sandport-{}", id()))
}

// Replace our file with the one it replaced. A guest can save at any moment, so check what came
// out, and swap again if it is not ours.
fn swap_back(staged: &Path, target: &Path, published: &Metadata) -> io::Result<()> {
    let spare = spare(target);
    let original = fs::symlink_metadata(staged)?;
    rename_with(staged, &spare, RenameFlags::NOREPLACE)?;
    let mut expected = published.clone();
    loop {
        let current = match fs::symlink_metadata(target) {
            Err(e) if e.kind() == ErrorKind::NotFound => {
                return rename_with(&spare, target, RenameFlags::NOREPLACE);
            }
            current => current?,
        };
        if !same(&current, &expected) {
            break;
        }
        let placed = fs::symlink_metadata(&spare)?;
        rename_with(&spare, target, RenameFlags::EXCHANGE)?;
        if same(&fs::symlink_metadata(&spare)?, &expected) {
            break;
        }
        expected = placed;
    }
    // Keep a save that the guest has already replaced with a newer one. It is not ours to delete.
    let left = fs::symlink_metadata(&spare)?;
    if same(&left, published) || same(&left, &original) {
        rename_with(&spare, staged, RenameFlags::NOREPLACE)?;
    }
    Ok(())
}

// Remove our file, but put back anything that a guest saved in its place.
fn take_out(staged: &Path, target: &Path, published: &Metadata) -> io::Result<()> {
    if !same(&fs::symlink_metadata(target)?, published) {
        return Ok(());
    }
    let spare = spare(target);
    rename_with(target, &spare, RenameFlags::NOREPLACE)?;
    let ours = same(&fs::symlink_metadata(&spare)?, published);
    let destination = if ours { staged } else { target };
    rename_with(&spare, destination, RenameFlags::NOREPLACE)
}

enum Undo {
    RemoveDir(String),
    Publish(String, String, Metadata, bool),
    Rename(String, String, File),
    Remove(String, String),
}

pub(super) struct Transaction<'a> {
    volume: &'a Volume,
    staging: Scratch,
    undo: Vec<Undo>,
}

impl<'a> Transaction<'a> {
    pub(super) fn new(volume: &'a Volume) -> Result<Self> {
        Ok(Self {
            volume,
            staging: Scratch::new(volume.parent())?,
            undo: vec![],
        })
    }
    pub(super) fn mkdir(&mut self, path: &str) -> Result<File> {
        let mut dir = File::open(&self.volume.root)?;
        let mut len = 0;
        for part in path.split_terminator('/') {
            len += part.len();
            let created = match mkdirat(&dir, part, Mode::from_raw_mode(0o755)) {
                Ok(()) => {
                    self.undo.push(Undo::RemoveDir(path[..len].to_string()));
                    true
                }
                Err(e) if e == rustix::io::Errno::EXIST => false,
                Err(e) => return Err(file_error(e.into())),
            };
            dir = child_dir(&dir, part.as_ref()).map_err(file_error)?;
            if created && dir.metadata()?.uid() == rustix::process::geteuid().as_raw() {
                dir.set_permissions(Permissions::from_mode(0o777))?;
            }
            len += 1;
        }
        Ok(dir)
    }

    /// Publish a file and return the metadata of the one it replaced.
    pub(super) fn put(
        &mut self,
        path: &str,
        temp: NamedTempFile,
        overwrite: bool,
    ) -> Result<Option<Metadata>> {
        let (parent, name) = split(path);
        let dir = self.mkdir(parent)?;
        let slot = self.undo.len().to_string();
        let staged = self.staging.path().join(&slot);
        temp.persist(&staged).map_err(|e| e.error)?;
        let existing = metadata(&self.volume.root, path)?;
        let exchange = existing.is_some();
        if exchange && (!overwrite || existing.is_some_and(|m| m.is_dir())) {
            return Err(exists());
        }
        let flags = if exchange {
            RenameFlags::EXCHANGE
        } else {
            RenameFlags::NOREPLACE
        };
        let published = fs::symlink_metadata(&staged)?;
        renameat_with(CWD, &staged, &dir, name, flags).map_err(|e| file_error(e.into()))?;
        self.undo
            .push(Undo::Publish(path.into(), slot, published, exchange));
        Ok(exchange
            .then(|| fs::symlink_metadata(&staged))
            .transpose()?)
    }

    pub(super) fn remove(&mut self, path: &str) -> Result<()> {
        let (parent, name) = split(path);
        let dir = directory(&self.volume.root, parent, false).map_err(file_error)?;
        let slot = self.undo.len().to_string();
        fs::rename(descriptor(&dir).join(name), self.staging.path().join(&slot))
            .map_err(file_error)?;
        self.undo.push(Undo::Remove(path.into(), slot));
        Ok(())
    }

    pub(super) fn commit(
        mut self,
        changed: usize,
        deleted: usize,
        upload: Option<&str>,
    ) -> Result<Value> {
        let commit = self.volume.record("api", changed, deleted, upload)?;
        self.undo.clear();
        Ok(result(&commit))
    }

    fn rollback(&self, undo: Undo) -> io::Result<()> {
        let locate = |path: &str| {
            let (parent, name) = split(path);
            let dir = directory(&self.volume.root, parent, false)?;
            Ok::<_, io::Error>((descriptor(&dir).join(name), dir))
        };
        match undo {
            Undo::RemoveDir(path) => {
                let (target, _pin) = locate(&path)?;
                fs::remove_dir(target)
            }
            Undo::Publish(path, slot, published, exchange) => {
                let (target, _pin) = locate(&path)?;
                let staged = self.staging.path().join(slot);
                if exchange {
                    swap_back(&staged, &target, &published)
                } else {
                    take_out(&staged, &target, &published)
                }
            }
            Undo::Rename(src, dst, moved) => {
                let (from, _a) = locate(&dst)?;
                let (to, _b) = locate(&src)?;
                let moved = moved.metadata()?;
                let current = fs::symlink_metadata(&from)?;
                if (current.dev(), current.ino()) != (moved.dev(), moved.ino()) {
                    return Ok(());
                }
                // One rename, so that the entry always has a name. If a guest saves here first,
                // its file gets the old name. If a guest took that name, the entry stays here.
                rename_with(&from, &to, RenameFlags::NOREPLACE)
            }
            Undo::Remove(path, slot) => {
                let (target, _pin) = locate(&path)?;
                let staged = self.staging.path().join(slot);
                let folder = fs::symlink_metadata(&staged)?.is_dir();
                match rename_with(&staged, &target, RenameFlags::NOREPLACE) {
                    Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                        // A folder can replace only an empty folder.
                        if folder && fs::rename(&staged, &target).is_ok() {
                            return Ok(());
                        }
                        // A guest uses the name again. Keep both.
                        rename_with(&staged, &spare(&target), RenameFlags::NOREPLACE)
                    }
                    result => result,
                }
            }
        }
    }
}

impl Drop for Transaction<'_> {
    fn drop(&mut self) {
        while let Some(undo) = self.undo.pop() {
            if self.rollback(undo).is_err() {
                eprintln!("Unable to roll back a volume mutation");
            }
        }
    }
}

impl Volume {
    pub(super) fn write_file(
        &self,
        q: &HashMap<String, String>,
        headers: &HeaderMap,
        temp: NamedTempFile,
    ) -> Result<Response> {
        let path = file_path(q.get("path").ok_or_else(invalid_path)?)?;
        let overwrite = match q.get("overwrite").map(String::as_str) {
            Some("true") => true,
            Some("false") => false,
            None => headers.contains_key(header::IF_MATCH),
            _ => return Err(invalid()),
        };
        let mode = q
            .get("mode")
            .map(|s| u32::from_str_radix(s, 8))
            .transpose()
            .map_err(|_| invalid())?;
        let mtime = q
            .get("mtime_ms")
            .map(|s| s.parse::<u64>())
            .transpose()
            .map_err(|_| invalid())?;
        attributes(temp.as_file(), mode, mtime)?;
        let size = temp.as_file().metadata()?.len();
        let old = metadata(&self.root, path)?;
        matches_version(headers, old.as_ref())?;
        let replaced = check_target(&self.root, path, overwrite)?;
        self.check_quota(size, replaced)?;
        // The old contents are gone once this file replaces them.
        temp.as_file().sync_all()?;
        let mut tx = Transaction::new(self)?;
        let displaced = tx.put(path, temp, overwrite)?;
        // A guest can save the file after the check above.
        if headers.get(header::IF_MATCH).is_some_and(|v| v != "*")
            && !displaced.zip(old).is_some_and(|(a, b)| same(&a, &b))
        {
            return Err(stale());
        }
        let meta = metadata(&self.root, path)?.ok_or_else(storage_error)?;
        let mut answer = tx.commit(1, 0, None)?;
        answer["path"] = format!("/{path}").into();
        answer["size"] = size.into();
        answer["version"] = version(&meta).into();
        Ok((StatusCode::CREATED, Json(answer)).into_response())
    }

    fn mutation(&self, mut outcome: Value, path: &str, action: &str) -> Json<Value> {
        outcome["path"] = format!("/{path}").into();
        if !self.block {
            outcome["outcome"] = action.into();
            outcome["stamp"] = outcome["commit_id"].clone();
        }
        Json(outcome)
    }

    pub(super) fn remove(&self, q: &HashMap<String, String>) -> Result<Response> {
        let path = file_path(q.get("path").ok_or_else(invalid_path)?)?;
        let meta = metadata(&self.root, path)?
            .ok_or_else(|| err(404, "file_not_found", "File not found"))?;
        if meta.is_dir() && !q.get("recursive").is_some_and(|v| v == "true") {
            let dir = directory(&self.root, path, false).map_err(file_error)?;
            if fs::read_dir(descriptor(&dir))?.next().is_some() {
                return Err(err(409, "directory_not_empty", "Folder is not empty"));
            }
        }
        let mut tx = Transaction::new(self)?;
        tx.remove(path)?;
        Ok(self
            .mutation(tx.commit(0, 1, None)?, path, "removed")
            .into_response())
    }

    pub(super) fn folder(&self, body: Value) -> Result<Response> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Folder {
            path: String,
        }
        let req: Folder = serde_json::from_value(body)?;
        let path = file_path(&req.path)?;
        let mut tx = Transaction::new(self)?;
        tx.mkdir(path)?;
        Ok((
            StatusCode::CREATED,
            self.mutation(tx.commit(1, 0, None)?, path, "created"),
        )
            .into_response())
    }

    pub(super) fn move_file(&self, body: Value) -> Result<Response> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Move {
            src: String,
            dst: String,
            #[serde(default)]
            overwrite: bool,
        }
        let req: Move = serde_json::from_value(body)?;
        let src = file_path(&req.src)?;
        let dst = file_path(&req.dst)?;
        if src == dst || dst.starts_with(&format!("{src}/")) || src.starts_with(&format!("{dst}/"))
        {
            return Err(invalid_path());
        }
        let mut tx = Transaction::new(self)?;
        let (from, name) = split(src);
        let (to, new_name) = split(dst);
        let from = directory(&self.root, from, false).map_err(file_error)?;
        let to = tx.mkdir(to)?;
        if metadata(&self.root, dst)?.is_some() {
            check_target(&self.root, dst, req.overwrite)?;
            tx.remove(dst)?;
        }
        // An open file keeps its inode number from being reused.
        let moved = openat(
            &from,
            name,
            OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|e| file_error(e.into()))?;
        renameat_with(&from, name, &to, new_name, RenameFlags::NOREPLACE)
            .map_err(|e| file_error(e.into()))?;
        tx.undo
            .push(Undo::Rename(src.into(), dst.into(), moved.into()));
        Ok(self
            .mutation(tx.commit(1, 1, None)?, dst, "moved")
            .into_response())
    }
}
