use super::*;
use rustix::{
    fs::{CWD, RenameFlags, SeekFrom as SeekPoint, renameat_with, seek, syncfs},
    io::Errno,
    time::{ClockId, Timespec, clock_gettime},
};
use std::{
    io::{BufRead, BufReader, Read},
    os::unix::fs::{OpenOptionsExt, symlink},
    time::SystemTime,
};

const ENTRY_LIMIT: usize = 200_000;
// Commits keep every path in memory. A guest can make each one 4 KiB long.
const PATH_LIMIT: usize = 64 << 20;
const KEEP_COMMITS: usize = 32;
const FLUSH_EACH: usize = 32;

// Save new files before anything refers to them. Flushing a few files one by one avoids waiting
// for other tenants' data. A large batch is much faster with one flush of the file system.
#[derive(Default)]
pub(super) struct Flush(usize);

impl Flush {
    pub(super) fn add(&mut self, file: &File) -> io::Result<()> {
        self.0 += 1;
        if self.0 <= FLUSH_EACH {
            file.sync_all()?;
        }
        Ok(())
    }
    pub(super) fn finish(self, dir: &Path) -> io::Result<()> {
        if self.0 > FLUSH_EACH {
            syncfs(File::open(dir)?)?;
        }
        Ok(())
    }
}

#[derive(Default)]
struct Usage {
    bytes: u64,
    files: usize,
    dirs: usize,
    entries: usize,
    newest: Option<SystemTime>,
    stopped: bool,
}

impl Usage {
    fn add(&mut self, meta: &Metadata) {
        self.entries += 1;
        if meta.is_file() {
            self.bytes = self.bytes.saturating_add(meta.len());
            self.files += 1;
        }
        if meta.is_dir() {
            self.dirs += 1;
        }
        self.newest = self.newest.max(meta.modified().ok());
    }
}

// Traverse with pinned parent directories. The guest can replace any name while we walk.
fn walk(
    root: &Path,
    mut visit: impl FnMut(&File, &str, &str, &Metadata) -> Result<()>,
) -> Result<Usage> {
    let mut usage = Usage::default();
    let mut path_bytes = 0;
    let mut pending = vec![String::new()];
    while let Some(path) = pending.pop() {
        let dir = match directory(root, &path, false) {
            // The guest deleted this folder after we listed its parent.
            Err(e) if e.kind() == ErrorKind::NotFound && !path.is_empty() => continue,
            dir => dir.map_err(file_error)?,
        };
        for item in fs::read_dir(descriptor(&dir)).map_err(file_error)? {
            if usage.entries == ENTRY_LIMIT || path_bytes > PATH_LIMIT {
                usage.stopped = true;
                return Ok(usage);
            }
            let name = item
                .map_err(file_error)?
                .file_name()
                .into_string()
                .map_err(|_| invalid_path())?;
            let sub = if path.is_empty() {
                name.clone()
            } else {
                format!("{path}/{name}")
            };
            if sub.len() >= 4096 {
                return Err(invalid_path());
            }
            path_bytes += sub.len();
            let meta = match fs::symlink_metadata(descriptor(&dir).join(&name)) {
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                meta => meta.map_err(file_error)?,
            };
            usage.add(&meta);
            visit(&dir, &name, &sub, &meta)?;
            if meta.is_dir() {
                pending.push(sub);
            }
        }
    }
    Ok(usage)
}

pub(super) fn usage(root: &Path, path: &str, commit: &Value, quota: u64) -> Result<Value> {
    let (parent, name) = split(path);
    let meta = directory(root, parent, false).and_then(|dir| {
        if path.is_empty() {
            dir.metadata()
        } else {
            fs::symlink_metadata(descriptor(&dir).join(name))
        }
    });
    let mut totals = Usage::default();
    let kind = match meta {
        Err(e) if e.kind() == ErrorKind::NotFound => None,
        Err(e) => return Err(file_error(e)),
        Ok(meta) if meta.is_dir() => {
            let dir = directory(root, path, false).map_err(file_error)?;
            totals = walk(&descriptor(&dir), |_, _, _, _| Ok(()))?;
            Some("dir")
        }
        Ok(meta) if meta.is_file() => {
            totals.add(&meta);
            Some("file")
        }
        _ => return Err(invalid_path()),
    };
    let limit = capacity(root, quota)?;
    Ok(
        json!({"path":format!("/{path}"),"commit_id":commit,"type":kind,"bytes":totals.bytes,
        "files":totals.files,"dirs":totals.dirs,"complete":!totals.stopped,
        "stopped":totals.stopped.then_some("entries"),"sub_path_max_bytes":limit,
        "mountable":(!totals.stopped).then_some(kind!=Some("file") && totals.bytes<=limit)}),
    )
}

fn capacity(root: &Path, quota: u64) -> Result<u64> {
    let storage = fstatvfs(File::open(root)?).map_err(io::Error::from)?;
    let bytes = storage.f_blocks.saturating_mul(storage.f_frsize);
    Ok(if quota > 0 { quota.min(bytes) } else { bytes })
}

fn missing_commit() -> ApiError {
    err(404, "commit_not_found", "Volume commit not found")
}

type Versions = HashMap<String, String>;

impl Volume {
    // Collection reads only touch service metadata, even on large mounted workspaces.
    pub(super) fn summary(&self, name: &str) -> Result<Value> {
        let created = DateTime::<Utc>::from(fs::metadata(self.parent().join("id"))?.modified()?);
        let head = self.head()?;
        Ok(json!({
            "id":self.id,"name":name,"kind":"volume","type":if self.block{"block"}else{"sharedfs"},
            "temporary":false,"size_limit_bytes":capacity(&self.root, self.quota)?,
            "head_commit_id":head["id"],"last_commit_at":head["created_at"],"created_at":created
        }))
    }

    pub(super) fn info(&self, name: &str, usage_only: bool) -> Result<Value> {
        let totals = walk(&self.root, |_, _, _, _| Ok(()))?;
        let root = fs::metadata(&self.root)?;
        let updated = DateTime::<Utc>::from(
            totals
                .newest
                .unwrap_or(root.modified()?)
                .max(root.modified()?),
        );
        let scan = json!({"used_bytes":(!totals.stopped).then_some(totals.bytes),"file_count":(!totals.stopped).then_some(totals.files),
            "last_change_at":updated,"too_large":totals.stopped});
        if usage_only {
            return Ok(scan);
        }
        let mut info = self.summary(name)?;
        let max = info["size_limit_bytes"]
            .as_u64()
            .ok_or_else(storage_error)?;
        info["logical_bytes"] = scan["used_bytes"].clone();
        info["file_count"] = scan["file_count"].clone();
        info["updated_at"] = json!(updated);
        info["usage"] = json!({"logical_bytes":scan["used_bytes"],"file_count":scan["file_count"],
            "free_bytes":(!totals.stopped).then_some(max.saturating_sub(totals.bytes)),"scan":scan});
        info["limits"] = json!({"size_bytes":max,"single_put_max_bytes":FILE_LIMIT,"max_file_bytes":upload::MAX_BYTES,"sub_path_max_bytes":max});
        info["storage"] = "local_directory".into();
        info["history_scope"] = "api_writes".into();
        info["history_limit"] = KEEP_COMMITS.into();
        Ok(info)
    }

    pub(super) fn history(&self) -> Result<Vec<Value>> {
        match fs::read(self.parent().join("history.json")) {
            Ok(bytes) => {
                let commits: Vec<Value> =
                    serde_json::from_slice(&bytes).map_err(|_| storage_error())?;
                if commits.len() > KEEP_COMMITS
                    || commits.iter().any(|c| {
                        c["volume_id"] != self.id
                            || !c["id"]
                                .as_str()
                                .and_then(|id| id.strip_prefix("cmt_"))
                                .is_some_and(|s| {
                                    s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit())
                                })
                    })
                {
                    return Err(storage_error());
                }
                Ok(commits)
            }
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(vec![]),
            Err(e) => Err(e.into()),
        }
    }

    pub(super) fn head(&self) -> Result<Value> {
        Ok(self.history()?.into_iter().next().unwrap_or(Value::Null))
    }

    pub(super) fn commit_info(&self, reference: &str) -> Result<Value> {
        self.history()?
            .into_iter()
            .find(|c| reference == "head" || c["id"] == reference)
            .ok_or_else(missing_commit)
    }

    pub(super) fn commits(&self, q: &HashMap<String, String>) -> Result<Response> {
        let mut history = self.history()?;
        if let Some(before) = q.get("before") {
            let pos = history
                .iter()
                .position(|c| c["id"] == *before)
                .ok_or_else(missing_commit)?;
            history.drain(..=pos);
        }
        let limit = q
            .get("limit")
            .map_or(Ok(100), |s| s.parse::<usize>().map_err(|_| invalid()))?
            .clamp(1, 1000);
        let more = history.len() > limit;
        history.truncate(limit);
        Ok(
            Json(json!({"commits":history,"next_cursor":more.then(||&history[limit-1]["id"])}))
                .into_response(),
        )
    }

    pub(super) fn snapshot(&self, commit: &Value) -> Result<(PathBuf, Versions)> {
        let dir = self
            .parent()
            .join(commit["id"].as_str().ok_or_else(missing_commit)?);
        Ok((
            dir.join("files"),
            serde_json::from_slice(&fs::read(dir.join("versions.json"))?)
                .map_err(|_| storage_error())?,
        ))
    }

    // Files whose copies the next commit cannot trust. Without a list, as in snapshots from v1.4.0
    // and earlier, it can trust none.
    fn unsealed(&self, commit: &Value) -> Option<Vec<String>> {
        let dir = self.parent().join(commit["id"].as_str()?);
        serde_json::from_slice(&fs::read(dir.join("unsealed.json")).ok()?).ok()
    }

    pub(super) fn record(
        &self,
        kind: &str,
        changed: usize,
        deleted: usize,
        upload: Option<&str>,
    ) -> Result<Value> {
        let mut history = self.history()?;
        let head = history.first().cloned().unwrap_or_default();
        let base = if head.is_null() {
            None
        } else {
            let (files, mut versions) = self.snapshot(&head)?;
            // An empty version matches no file.
            if let Some(unsealed) = self.unsealed(&head) {
                for path in unsealed {
                    if let Some(version) = versions.get_mut(&path) {
                        version.clear();
                    }
                }
            } else {
                versions.values_mut().for_each(String::clear);
            }
            Some((files, versions))
        };
        let temp = Scratch::new(self.parent())?;
        let (totals, versions, unsealed) =
            copy_tree(&self.root, &temp.path().join("files"), base, self.quota)?;
        save_json(&temp.path().join("unsealed.json"), &unsealed)?;
        save_json(&temp.path().join("versions.json"), &versions)?;
        let id = format!("cmt_{}", id());
        let mut commit = json!({
            "id":id,"volume_id":self.id,"seq":head["seq"].as_u64().unwrap_or(0)+1,
            "on_head":true,"kind":kind,"parent_id":head["id"],"base_id":head["id"],"merged_from":[],
            "author":{"kind":"api_key","id":null},"created_at":Utc::now(),"logical_bytes":totals.bytes,"file_count":totals.files,
            "stats":{"changed_paths":changed,"deleted_paths":deleted},"tags":[]
        });
        if let Some(upload) = upload {
            commit["upload_id"] = upload.into();
        }
        history.insert(0, commit.clone());
        let retired = if history.len() > KEEP_COMMITS {
            history.pop()
        } else {
            None
        };
        let dest = self.parent().join(&id);
        fs::rename(temp.path(), &dest)?;
        if let Err(e) = save_json(&self.parent().join("history.json"), &history) {
            let _ = remove_tree(&dest);
            return Err(e);
        }
        if let Some(retired) = retired.and_then(|v| v["id"].as_str().map(str::to_owned)) {
            let _ = remove_tree(&self.parent().join(retired));
        }
        Ok(commit)
    }

    pub(super) fn restore(&self, body: Value) -> Result<Response> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Restore {
            to: String,
        }
        let request: Restore = serde_json::from_value(body)?;
        let (from, _) = self.snapshot(&self.commit_info(&request.to)?)?;
        let temp = Scratch::new(self.parent())?;
        let staged = temp.path().join("files");
        let (totals, ..) = copy_tree(&from, &staged, None, self.quota)?;
        fs::set_permissions(&staged, Permissions::from_mode(0o777))?;
        let exchange = || {
            renameat_with(CWD, &staged, CWD, &self.root, RenameFlags::EXCHANGE)
                .map_err(io::Error::from)
        };
        exchange()?;
        match self.record("restore", totals.entries, 0, None) {
            Ok(commit) => Ok(Json(commit).into_response()),
            Err(e) => {
                exchange()?;
                Err(e)
            }
        }
    }

    pub(super) fn uploaded(&self, upload: &str) -> Result<Option<Value>> {
        Ok(self
            .history()?
            .into_iter()
            .find(|c| c["upload_id"] == upload))
    }
}

// File times come from a coarse clock, so another write in the same tick keeps the version.
fn settled(meta: &Metadata, now: Timespec) -> bool {
    let age =
        (now.tv_sec - meta.ctime()).saturating_mul(1_000_000_000) + now.tv_nsec - meta.ctime_nsec();
    age >= 20_000_000
}

// Decides whether the next commit may reuse a copy. That is safe only if every write that the copy
// misses will change the file version. Never wait for a guest here. Copy the file again instead.
#[derive(Default)]
struct Seal {
    files: usize,
    synced: Option<Option<Timespec>>,
}

impl Seal {
    fn holds(&mut self, src: &File, meta: &Metadata) -> bool {
        let now = clock_gettime(ClockId::RealtimeCoarse);
        if !settled(meta, now) {
            return false;
        }
        // Writeback protects mapped pages again, so the next mapped write updates the version.
        self.files += 1;
        let protected = if self.files <= FLUSH_EACH {
            let flags = libc::SYNC_FILE_RANGE_WAIT_BEFORE
                | libc::SYNC_FILE_RANGE_WRITE
                | libc::SYNC_FILE_RANGE_WAIT_AFTER;
            // SAFETY: src is an open file and the call takes no pointers.
            unsafe { libc::sync_file_range(src.as_raw_fd(), 0, 0, flags) == 0 }
        } else {
            self.synced
                .get_or_insert_with(|| syncfs(src).is_ok().then_some(now))
                .is_some_and(|before| settled(meta, before))
        };
        // A write sets the version before its data. This seek waits for one in progress. It finds
        // no data in an empty file.
        protected && matches!(seek(src, SeekPoint::Data(0)), Ok(_) | Err(Errno::NXIO))
    }
}

// Compare a live file with our copy of an earlier version. The caller checks afterwards that the
// live file did not change meanwhile.
fn identical(live: &File, meta: &Metadata, copy: &File) -> io::Result<bool> {
    let old = copy.metadata()?;
    if (old.len(), old.mode() & 0o777, old.modified()?)
        != (meta.len(), meta.mode() & 0o777, meta.modified()?)
    {
        return Ok(false);
    }
    let mut live = BufReader::with_capacity(1 << 17, live.take(meta.len()));
    let mut copy = BufReader::with_capacity(1 << 17, copy);
    loop {
        let (a, b) = (live.fill_buf()?, copy.fill_buf()?);
        let len = a.len().min(b.len());
        if len == 0 {
            return Ok(a.is_empty() && b.is_empty());
        }
        if a[..len] != b[..len] {
            return Ok(false);
        }
        live.consume(len);
        copy.consume(len);
    }
}

// Only private snapshots share unchanged inodes. Never hard-link mutable guest data into history.
fn copy_tree(
    root: &Path,
    dest: &Path,
    base: Option<(PathBuf, Versions)>,
    quota: u64,
) -> Result<(Usage, Versions, Vec<String>)> {
    fs::create_dir(dest)?;
    let mut versions = Versions::new();
    let mut dirs = Vec::new();
    let mut size = 0u64;
    let mut flush = Flush::default();
    let mut seal = Seal::default();
    let mut unsealed = Vec::new();
    let changed = || err(409, "file_changed", "Volume changed during commit");
    let vanished = |e: io::Error| match e.kind() {
        ErrorKind::NotFound => changed(),
        _ => file_error(e),
    };
    let totals = walk(root, |dir, name, sub, meta| {
        let target = dest.join(sub);
        if meta.is_dir() {
            fs::create_dir(&target)?;
            dirs.push((target, meta.mode() & 0o777, meta.modified()?));
        } else if meta.is_symlink() {
            symlink(
                fs::read_link(descriptor(dir).join(name)).map_err(vanished)?,
                target,
            )?;
        } else if meta.is_file() {
            size = size.saturating_add(meta.len());
            if quota != 0 && size > quota {
                return Err(err(403, "quota_exceeded", "Volume byte limit exceeded"));
            }
            let path = format!("/{sub}");
            let stamp = version(meta);
            if let Some((prior, prior_versions)) = &base
                && prior_versions.get(&path) == Some(&stamp)
            {
                fs::hard_link(prior.join(sub), &target)?;
            } else {
                let pin = File::from(
                    openat(
                        dir,
                        name,
                        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                        Mode::empty(),
                    )
                    .map_err(|e| vanished(e.into()))?,
                );
                if !pin.metadata()?.is_file() || version(&pin.metadata()?) != stamp {
                    return Err(changed());
                }
                // A guest can hold a lease on the file, which would block a plain open for 45 seconds.
                let mut src = File::options()
                    .read(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(descriptor(&pin))
                    .map_err(|e| match e.kind() {
                        ErrorKind::WouldBlock => changed(),
                        _ => file_error(e),
                    })?;
                if !seal.holds(&src, meta) {
                    unsealed.push(path.clone());
                }
                src.rewind()?;
                // Look up only files that were recorded. Any other path can lead through a guest's
                // link to a file of the host.
                let twin = base
                    .as_ref()
                    .filter(|(_, prior_versions)| prior_versions.contains_key(&path))
                    .map(|(prior, _)| prior.join(sub));
                let saved = if let Some(twin) = twin
                    && let Ok(copy) = File::open(&twin)
                    && identical(&src, meta, &copy)?
                {
                    fs::hard_link(twin, &target)?;
                    copy
                } else {
                    src.rewind()?;
                    let mut dst = File::create_new(&target)?;
                    if io::copy(&mut src.take(meta.len()), &mut dst)? != meta.len() {
                        return Err(changed());
                    }
                    dst.set_permissions(Permissions::from_mode(meta.mode() & 0o777))?;
                    dst.set_modified(meta.modified()?)?;
                    dst
                };
                // Check before the slow flush, which would give a busy guest time to interfere.
                if version(&pin.metadata()?) != stamp {
                    return Err(changed());
                }
                flush.add(&saved)?;
            }
            versions.insert(path, stamp);
        } else {
            return Err(err(
                422,
                "unsupported_file",
                "Cannot save special files in volume history",
            ));
        }
        Ok(())
    })?;
    if totals.stopped {
        return Err(err(
            413,
            "volume_too_large",
            "Volume history supports at most 200000 entries and 64 MiB of paths",
        ));
    }
    for (path, mode, modified) in dirs.into_iter().rev() {
        let dir = File::open(path)?;
        dir.set_permissions(Permissions::from_mode(mode))?;
        dir.set_modified(modified)?;
    }
    flush.finish(dest)?;
    Ok((totals, versions, unsealed))
}

impl Volume {
    pub(super) fn check_quota(&self, bytes: u64, replaced: u64) -> Result<()> {
        if self.quota == 0 {
            return Ok(());
        }
        let usage = walk(&self.root, |_, _, _, _| Ok(()))?;
        if usage.stopped || usage.bytes.saturating_sub(replaced).saturating_add(bytes) > self.quota
        {
            return Err(err(403, "quota_exceeded", "Volume byte limit exceeded"));
        }
        Ok(())
    }
}

#[test]
fn a_copy_is_reusable_only_if_later_writes_must_change_the_version() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("file");
    fs::write(&path, "x").unwrap();
    let file = File::open(&path).unwrap();
    let meta = file.metadata().unwrap();
    let mut now = clock_gettime(ClockId::RealtimeCoarse);
    (now.tv_sec, now.tv_nsec) = (meta.ctime(), meta.ctime_nsec());
    assert!(!settled(&meta, now));
    now.tv_sec -= 1;
    assert!(!settled(&meta, now), "the clock was set back");
    now.tv_sec += 2;
    assert!(settled(&meta, now));
    std::thread::sleep(std::time::Duration::from_millis(50));
    // Neither call works on a path descriptor, as on a file system that lacks them.
    let flags = OFlags::PATH | OFlags::CLOEXEC;
    let path = File::from(openat(CWD, &path, flags, Mode::empty()).unwrap());
    for files in [0, FLUSH_EACH] {
        let seal = || Seal {
            files,
            synced: None,
        };
        assert!(seal().holds(&file, &meta));
        assert!(!seal().holds(&path, &meta));
    }
}
