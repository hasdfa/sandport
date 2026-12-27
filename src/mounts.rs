use crate::{
    App, Config, Result, Sandbox, err, read_json,
    sandbox::busy,
    unsupported,
    volumes::{self, MOUNT_LIMIT, MountRequest, Volumes},
};
use axum::{
    Json,
    extract::Request,
    http::{Method, StatusCode},
    response::{IntoResponse, Response},
};
use percent_encoding::percent_decode_str;
use rustix::{
    fs::{AtFlags, CWD, StatxFlags, statx},
    mount::{
        MountPropagationFlags as Propagation, MoveMountFlags as Move, OpenTreeFlags as Tree,
        UnmountFlags, mount_bind, mount_change, move_mount, open_tree, unmount,
    },
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    path::{Path, PathBuf},
};

fn unavailable() -> crate::ApiError {
    err(
        503,
        "mount_unavailable",
        "Live mounts require a dedicated Linux Docker host with mount privileges and shared propagation",
    )
}
fn invalid() -> crate::ApiError {
    err(
        400,
        "invalid_mount",
        "Expected a single folder under /drives",
    )
}
fn missing() -> crate::ApiError {
    err(404, "mount_not_found", "No such mount")
}
fn folder(path: &str) -> Result<&str> {
    path.strip_prefix("/drives/")
        .filter(|s| {
            !matches!(*s, "" | "." | "..")
                && s.len() <= 255
                && !s.contains('/')
                && !s.chars().any(char::is_control)
        })
        .ok_or_else(invalid)
}
fn root(c: &Config, b: &Sandbox) -> PathBuf {
    c.dir.join("live").join(&b.id)
}

fn mounted(path: &Path) -> Result<bool> {
    let id = |p: &Path| {
        let stat = statx(CWD, p, AtFlags::SYMLINK_NOFOLLOW, StatxFlags::MNT_ID)
            .map_err(|_| unavailable())?;
        if stat.stx_mask & StatxFlags::MNT_ID.bits() == 0 {
            return Err(unavailable());
        }
        Ok(stat.stx_mnt_id)
    };
    Ok(id(path)? != id(path.parent().ok_or_else(invalid)?)?)
}

pub fn guest_status(path: &str) -> std::io::Result<()> {
    let bad = || std::io::Error::other("Cannot inspect guest mount");
    folder(path).map_err(|_| bad())?;
    let path = Path::new(path);
    if !path.try_exists()? || !mounted(path).map_err(|_| bad())? {
        println!("absent");
    } else {
        let info = path.symlink_metadata()?;
        let readonly = rustix::fs::statvfs(path)?
            .f_flag
            .contains(rustix::fs::StatVfsMountFlags::RDONLY);
        println!("{} {} {readonly}", info.dev(), info.ino());
    }
    Ok(())
}

async fn confirm(b: &Sandbox, path: &str, expected: Option<(&Path, bool)>) -> Result<()> {
    if b.state != "running" {
        return Ok(());
    }
    let wanted = match expected {
        Some((target, readonly)) => {
            let info = target.symlink_metadata()?;
            format!("{} {} {readonly}", info.dev(), info.ino())
        }
        None => "absent".to_owned(),
    };
    let actual =
        crate::docker(&["exec", &b.container(), "/.sandport", "--mount-status", path]).await?;
    if actual != wanted {
        return Err(unavailable());
    }
    Ok(())
}

fn stage(path: &Path) -> Result<()> {
    fs::create_dir_all(path)?;
    if !path.symlink_metadata()?.is_dir() {
        return Err(invalid());
    }
    if !mounted(path)? {
        mount_bind(path, path).map_err(|_| unavailable())?;
        mount_change(path, Propagation::PRIVATE).map_err(|_| unavailable())?;
    }
    mount_change(path, Propagation::SHARED).map_err(|_| unavailable())
}

fn bind(source: &File, target: &Path, read_only: bool) -> Result<()> {
    let tree = open_tree(
        source,
        "",
        Tree::OPEN_TREE_CLONE | Tree::OPEN_TREE_CLOEXEC | Tree::AT_EMPTY_PATH,
    )
    .map_err(|_| unavailable())?;
    // Harden the detached mount before making it visible to a running guest.
    let attr = libc::mount_attr {
        attr_set: libc::MOUNT_ATTR_NODEV
            | libc::MOUNT_ATTR_NOSUID
            | if read_only {
                libc::MOUNT_ATTR_RDONLY
            } else {
                0
            },
        attr_clr: 0,
        propagation: libc::MS_PRIVATE,
        userns_fd: 0,
    };
    // SAFETY: the empty path refers to the owned tree fd and attr lives through the syscall.
    if unsafe {
        libc::syscall(
            libc::SYS_mount_setattr,
            tree.as_raw_fd(),
            c"".as_ptr(),
            libc::AT_EMPTY_PATH,
            &attr,
            size_of_val(&attr),
        )
    } != 0
    {
        return Err(unavailable());
    }
    move_mount(&tree, "", CWD, target, Move::MOVE_MOUNT_F_EMPTY_PATH).map_err(|_| unavailable())
}

async fn attach(volumes: &Volumes, base: &Path, m: &Value) -> Result<()> {
    let target = base.join(folder(m["mount_path"].as_str().ok_or_else(invalid)?)?);
    let req: MountRequest = serde_json::from_value(
        json!({"volume":m["volume_name"],"subdir":m["subdir"],"share":m["share"],"read_only":m["read_only"]}),
    )?;
    let path = volumes.live_path(&req).await?;
    if m["volume_id"]
        != path
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(invalid)?
    {
        return Err(invalid());
    }
    let source = volumes::directory(&path, &req.subdir, false)?;
    if !target.try_exists()? {
        fs::create_dir(&target)?;
    }
    let current = target.symlink_metadata()?;
    if !current.is_dir() {
        return Err(invalid());
    }
    if mounted(&target)? {
        let wanted = source.metadata()?;
        let flags = rustix::fs::statvfs(&target)
            .map_err(|_| unavailable())?
            .f_flag;
        if (wanted.dev(), wanted.ino()) != (current.dev(), current.ino())
            || flags.contains(rustix::fs::StatVfsMountFlags::RDONLY) != req.read_only
        {
            return Err(unavailable());
        }
        return Ok(());
    }
    bind(&source, &target, req.read_only)
}

fn detach(target: &Path) -> Result<()> {
    if !target.try_exists()? {
        return Ok(());
    }
    if !target.symlink_metadata()?.is_dir() {
        return Err(invalid());
    }
    if mounted(target)? {
        unmount(target, UnmountFlags::NOFOLLOW)
            .map_err(|_| err(409, "mount_busy", "Mount is in use"))?;
    }
    fs::remove_dir(target)?;
    Ok(())
}

fn live(m: &Value) -> bool {
    m["mount_path"]
        .as_str()
        .is_some_and(|s| s == "/drives" || s.starts_with("/drives/"))
}

pub async fn recover(c: &Config, volumes: &Volumes, b: &mut Sandbox) -> Result<()> {
    let base = root(c, b);
    stage(&base)?;
    reattach(volumes, &base, b).await;
    Ok(())
}

// Another guest can delete a shared folder. Report that mount instead of refusing to start.
async fn reattach(volumes: &Volumes, base: &Path, b: &mut Sandbox) {
    for m in b.mounts.iter_mut().filter(|m| live(m)) {
        let state = if attach(volumes, base, m).await.is_ok() {
            "mounted"
        } else {
            eprintln!(
                "{}",
                json!({"event":"live_mount_failed","id":b.id,"path":m["mount_path"]})
            );
            "failed"
        };
        m["state"] = state.into();
    }
}

pub async fn prepare(
    c: &Config,
    volumes: &Volumes,
    b: &Sandbox,
    args: &mut Vec<String>,
) -> Result<()> {
    let base = root(c, b);
    stage(&base)?;
    for m in b.mounts.iter().filter(|m| live(m)) {
        attach(volumes, &base, m).await?;
    }
    let original = std::mem::take(args);
    for (m, pair) in b.mounts.iter().zip(original.as_chunks::<2>().0) {
        if !m["mount_path"]
            .as_str()
            .is_some_and(|s| s.starts_with("/drives/"))
        {
            args.extend_from_slice(pair);
        }
    }
    args.extend(["--mount".into(),format!("type=bind,src={},target=/drives,readonly,bind-recursive=writable,bind-propagation=rslave",base.display())]);
    Ok(())
}

pub fn cleanup(c: &Config, b: &Sandbox) -> Result<()> {
    let base = root(c, b);
    if !base.try_exists()? {
        return Ok(());
    }
    for child in fs::read_dir(&base)? {
        detach(&child?.path())?;
    }
    detach(&base)
}

impl App {
    pub async fn volume_mounts(&self, name: &str) -> Result<Response> {
        let req = serde_json::from_value(json!({"volume":name}))?;
        let _admission = self.admission.lock().await;
        self.volumes.live_path(&req).await?;
        let boxes = self.boxes.lock().await;
        let mut mounts = Vec::new();
        for b in boxes.values() {
            for m in b.mounts.iter().filter(|m| m["volume_name"] == name) {
                let mut row = m.clone();
                row["sandbox_id"] = b.id.clone().into();
                if matches!(b.state.as_str(), "stopped" | "archived") {
                    row["state"] = "parked".into();
                }
                mounts.push(row);
            }
        }
        Ok(Json(json!({"mounts":mounts})).into_response())
    }

    pub async fn mount_route(&self, req: Request, sid: &str, encoded: &str) -> Result<Response> {
        let path = percent_decode_str(encoded)
            .decode_utf8()
            .map_err(|_| invalid())?;
        let method = req.method().clone();
        let body: Option<MountRequest> = if method == Method::POST {
            Some(read_json(req, false).await?)
        } else {
            None
        };
        let (_lease, mut b) = self.checkout(sid).await?;
        let index = b
            .mounts
            .iter()
            .position(|m| m["mount_path"] == path.as_ref());
        if method == Method::GET {
            return Ok(Json(b.mounts[index.ok_or_else(missing)?].clone()).into_response());
        }
        if !b.live_mounts {
            return Err(unsupported());
        }
        if matches!(b.state.as_str(), "provisioning" | "deleting") {
            return Err(err(409, "sandbox_busy", "Sandbox is being reconciled"));
        }
        let base = root(&self.config, &b);
        let target = base.join(folder(&path)?);
        if method == Method::DELETE {
            let i = index.ok_or_else(missing)?;
            b.inspect().await?;
            detach(&target)?;
            let record = b.mounts.remove(i);
            let publish = async {
                confirm(&b, &path, None).await?;
                self.publish(&b).await
            }
            .await;
            if let Err(e) = publish {
                attach(&self.volumes, &base, &record).await?;
                return Err(e);
            }
            return Ok(StatusCode::NO_CONTENT.into_response());
        }
        let m = body.ok_or_else(unsupported)?;
        if index.is_some() {
            return Err(err(409, "path_exists", "Mount path is occupied"));
        }
        if b.mounts.len() >= MOUNT_LIMIT {
            return Err(err(409, "quota_exceeded", "Too many mounts"));
        }
        b.inspect().await?;
        if b.state != "running" {
            return Err(err(409, "sandbox_not_running", "Sandbox not running"));
        }
        let _admission = self.admission.lock().await;
        if busy(&*self.boxes.lock().await, &m.volume, m.share == "node") {
            return Err(err(409, "volume_busy", "Volume already mounted"));
        }
        let mut planned = self
            .volumes
            .mounts(&BTreeMap::from([(path.to_string(), m)]))
            .await?;
        let mut record = planned.mounts.pop().ok_or_else(missing)?;
        record["sandbox_id"] = sid.into();
        // Keep the reservation durable so a restart can finish an interrupted mount.
        b.mounts.push(record.clone());
        self.publish(&b).await?;
        if let Err(e) = attach(&self.volumes, &base, &record).await {
            b.mounts.pop();
            self.publish(&b).await?;
            return Err(e);
        }
        if let Err(e) = confirm(&b, &path, Some((&target, record["read_only"] == true))).await {
            detach(&target)?;
            b.mounts.pop();
            self.publish(&b).await?;
            return Err(e);
        }
        Ok((StatusCode::CREATED, Json(record)).into_response())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_direct_drive_children_are_valid() {
        for name in [
            "/drives",
            "/drives/",
            "/drives/.",
            "/drives/..",
            "/drives/a/b",
            "/drives/../root",
            "/workspace",
            "/drives/\0",
        ] {
            assert!(folder(name).is_err());
        }
        assert_eq!(folder("/drives/Sales 2026").unwrap(), "Sales 2026");
    }

    #[tokio::test]
    async fn a_deleted_shared_folder_only_fails_its_own_mount() {
        let dir = tempfile::tempdir().unwrap();
        let volumes = Volumes::new(&Config::test(dir.path().to_owned())).unwrap();
        let req = Request::put("/v1/volumes/demo").body("{}".into()).unwrap();
        volumes.handle(req, false).await.unwrap();
        let request = serde_json::from_value(json!({"volume":"demo","subdir":"/team"})).unwrap();
        let mut b = Sandbox::default();
        b.mounts = volumes
            .mounts(&BTreeMap::from([("/drives/team".to_owned(), request)]))
            .await
            .unwrap()
            .mounts;
        let req = serde_json::from_value(json!({"volume":"demo"})).unwrap();
        let shared = volumes.live_path(&req).await.unwrap();
        fs::remove_dir(shared.join("team")).unwrap();
        reattach(&volumes, dir.path(), &mut b).await;
        // The reservation stays, so no other sandbox can take a private volume.
        assert_eq!(b.mounts.len(), 1);
        assert_eq!(b.mounts[0]["state"], "failed");
    }

    #[test]
    #[ignore = "requires an isolated Linux mount namespace with mount privileges"]
    fn isolated_mount_lifecycle() {
        use rustix::mount::{MountFlags, mount_bind_recursive, mount_remount};
        assert!(
            !fs::read_to_string("/proc/self/mountinfo")
                .unwrap()
                .contains(" shared:")
        );
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("source");
        fs::create_dir(&src).unwrap();
        let base = dir.path().join("stage");
        stage(&base).unwrap();
        let guest = dir.path().join("guest");
        fs::create_dir(&guest).unwrap();
        mount_bind_recursive(&base, &guest).unwrap();
        mount_change(&guest, Propagation::DOWNSTREAM | Propagation::REC).unwrap();
        mount_remount(&guest, MountFlags::BIND | MountFlags::RDONLY, "").unwrap();
        assert!(fs::write(guest.join("unmounted"), "denied").is_err());
        let source = File::open(&src).unwrap();
        let dest = base.join("folder");
        for readonly in [false, true] {
            fs::create_dir(&dest).unwrap();
            bind(&source, &dest, readonly).unwrap();
            assert!(mounted(&dest).unwrap());
            assert_eq!(
                fs::write(guest.join("folder/file"), "test").is_err(),
                readonly
            );
            assert_eq!(fs::read(src.join("file")).unwrap(), b"test");
            detach(&dest).unwrap();
            assert!(!guest.join("folder").exists());
        }
        detach(&guest).unwrap();
        detach(&base).unwrap();
    }
}
