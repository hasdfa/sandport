use crate::store::{self, DATABASE};
use rustix::fs::{Dir, Mode, OFlags, mkdirat, openat};
use sha2::{Digest, Sha256};
use std::{
    ffi::OsStr,
    fs::{self, File, Permissions},
    io::{self, BufReader, Error, Read, Seek, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt, PermissionsExt, fchown},
    },
    path::{Component, Path, PathBuf},
    time::{Duration, UNIX_EPOCH},
};
use tar::{Archive, Builder, Header};

const ROOTS: [&str; 4] = [DATABASE, "boxes", "templates", "volumes"];

fn invalid() -> Error {
    Error::new(
        io::ErrorKind::InvalidData,
        "Invalid or incomplete Sandport backup",
    )
}

// The first tar member records the SHA-256 of every byte that follows, including padding.
fn manifest(hash: Sha256) -> io::Result<[u8; 1024]> {
    let mut block = [0; 1024];
    let mut header = Header::new_ustar();
    header.set_path("sandport-v1.sha256")?;
    header.set_size(64);
    header.set_mode(0o600);
    header.set_cksum();
    block[..512].copy_from_slice(header.as_bytes());
    block[512..576].copy_from_slice(hex::encode(hash.finalize()).as_bytes());
    Ok(block)
}

struct Checked<T>(T, Sha256);

impl<T: Write> Write for Checked<T> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let n = self.0.write(data)?;
        self.1.update(&data[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

impl<T: Read> Read for Checked<T> {
    fn read(&mut self, data: &mut [u8]) -> io::Result<usize> {
        let n = self.0.read(data)?;
        self.1.update(&data[..n]);
        Ok(n)
    }
}

// Staging folders and deleted data that waits for its removal. Guests cannot create names here.
fn discarded(path: &Path) -> bool {
    let mut parts = path.iter().map(OsStr::as_bytes);
    let depth = match parts.next() {
        Some(b"boxes") => 1,
        Some(b"volumes") => 2,
        _ => 0,
    };
    parts.take(depth).any(|name| name.starts_with(b".tmp"))
}

fn append<W: Write>(tar: &mut Builder<W>, parent: &File, path: &Path) -> io::Result<()> {
    if path.as_os_str().len() >= 4096 || path.components().count() > 256 {
        return Err(Error::other(format!(
            "Backup path exceeds the supported length or depth: {}",
            path.display()
        )));
    }
    let file: File = openat(
        parent,
        path.file_name().ok_or_else(invalid)?,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::empty(),
    )?
    .into();
    let meta = file.metadata()?;
    let mut header = Header::new_gnu();
    header.set_metadata(&meta);
    if meta.is_dir() {
        tar.append_data(&mut header, path, io::empty())?;
        for item in Dir::read_from(&file)? {
            let item = item?;
            let name = item.file_name().to_bytes();
            let child = path.join(OsStr::from_bytes(name));
            if !matches!(name, b"." | b"..") && !discarded(&child) {
                append(tar, &file, &child)?;
            }
        }
    } else if meta.is_file() {
        let mut contents = (&file).take(meta.len());
        tar.append_data(&mut header, path, &mut contents)?;
        let after = file.metadata()?;
        if contents.limit() != 0
            || meta.len() != after.len()
            || meta.modified()? != after.modified()?
        {
            return Err(Error::other(
                "File changed during backup. Stop writers and retry",
            ));
        }
    } else {
        return Err(Error::other(
            "Only regular files and directories can be backed up",
        ));
    }
    Ok(())
}

#[cfg(test)]
fn create(dir: &Path, archive: &Path) -> io::Result<()> {
    create_from(dir, archive, dir)
}

pub fn create_from(dir: &Path, archive: &Path, database: &Path) -> io::Result<()> {
    let parent = archive
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let parent = fs::canonicalize(parent)?;
    if parent.starts_with(fs::canonicalize(dir)?) {
        return Err(Error::other(
            "Choose a backup file outside the data directory",
        ));
    }
    if archive.try_exists()? {
        return Err(Error::other("Backup destination already exists"));
    }
    store::verify(database)?;
    let db = File::open(database)?;
    let source = File::open(dir)?;
    let mut output = tempfile::NamedTempFile::new_in(&parent)?;
    output.write_all(&[0; 1024])?;
    let mut tar = Builder::new(Checked(output.as_file_mut(), Sha256::new()));
    let mut found = false;
    for root in ROOTS {
        let base = if root == DATABASE { database } else { dir };
        let meta = match base.join(root).symlink_metadata() {
            Ok(meta) => meta,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        if (root == DATABASE && !meta.is_file()) || (root != DATABASE && !meta.is_dir()) {
            return Err(Error::other("Unexpected type for Sandport data"));
        }
        append(
            &mut tar,
            if root == DATABASE { &db } else { &source },
            Path::new(root),
        )?;
        found = true;
    }
    if !found {
        return Err(Error::other("No Sandport data to back up"));
    }
    let hash = tar.into_inner()?.1;
    output.rewind()?;
    output.write_all(&manifest(hash)?)?;
    output.as_file().sync_all()?;
    verify(output.path())?;
    output.persist_noclobber(archive).map_err(|e| e.error)?;
    File::open(parent)?.sync_all()
}

fn metadata(file: &File, header: &Header, changed_owner: &mut bool) -> io::Result<()> {
    let uid = u32::try_from(header.uid()?).map_err(|_| invalid())?;
    let gid = u32::try_from(header.gid()?).map_err(|_| invalid())?;
    if uid == u32::MAX || gid == u32::MAX {
        return Err(invalid());
    }
    if rustix::process::geteuid().is_root() {
        fchown(file, Some(uid), Some(gid))?;
    } else {
        let actual = file.metadata()?;
        *changed_owner |= uid != actual.uid() || gid != actual.gid();
    }
    file.set_permissions(Permissions::from_mode(header.mode()? & 0o777))?;
    // The header stores times before 1970 as negative numbers.
    let seconds = header.mtime()?.cast_signed();
    let offset = Duration::from_secs(seconds.unsigned_abs());
    let time = if seconds < 0 {
        UNIX_EPOCH.checked_sub(offset)
    } else {
        UNIX_EPOCH.checked_add(offset)
    }
    .ok_or_else(invalid)?;
    file.set_modified(time)?;
    file.sync_all()
}

fn read_archive(archive: &Path, dir: Option<&File>) -> io::Result<()> {
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(archive)?;
    if !file.metadata()?.is_file() {
        return Err(invalid());
    }
    let mut reader = BufReader::new(file);
    let mut expected = [0; 1024];
    reader.read_exact(&mut expected)?;
    if !expected.starts_with(b"sandport-v1.sha256\0") {
        return Err(invalid());
    }
    let mut checked = Checked(reader, Sha256::new());
    let mut long_name = None;
    let mut directories = Vec::new();
    let mut changed_owner = false;
    let mut found = false;
    for entry in Archive::new(&mut checked).entries()?.raw(true) {
        let mut entry = entry?;
        let kind = entry.header().entry_type();
        if kind.is_gnu_longname() {
            if entry.size() > 4096 || long_name.is_some() {
                return Err(invalid());
            }
            let mut buf = Vec::new();
            entry.read_to_end(&mut buf)?;
            let name = buf.strip_suffix(&[0]).ok_or_else(invalid)?;
            long_name = Some(PathBuf::from(OsStr::from_bytes(name)));
            continue;
        }
        let path = long_name.take().unwrap_or(entry.path()?.into_owned());
        if path
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
            || path.components().count() > 256
            || path.as_os_str().as_bytes().contains(&0)
            || !ROOTS.iter().any(|s| path.starts_with(s))
            || (path.starts_with(DATABASE) && (path != Path::new(DATABASE) || !kind.is_file()))
            || (!path.starts_with(DATABASE) && path.components().count() == 1 && !kind.is_dir())
            || !(kind.is_file() || kind.is_dir() && entry.size() == 0)
        {
            return Err(invalid());
        }
        found = true;
        if let Some(dir) = dir {
            // Relative to the open directory, so its own path cannot push a long name over the limit.
            if kind.is_dir() {
                mkdirat(dir, &path, Mode::RWXU)?;
                directories.push((path, entry.header().clone()));
            } else {
                let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC;
                let mut file = File::from(openat(dir, &path, flags, Mode::RUSR | Mode::WUSR)?);
                if io::copy(&mut entry, &mut file)? != entry.size() {
                    return Err(invalid());
                }
                metadata(&file, entry.header(), &mut changed_owner)?;
            }
        }
    }
    // The tar reader stopped at the first zero block. Exactly one more must follow.
    let mut end = Vec::new();
    (&mut checked).take(513).read_to_end(&mut end)?;
    if !found || long_name.is_some() || end != [0; 512] || expected != manifest(checked.1)? {
        return Err(invalid());
    }
    if let Some(dir) = dir {
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
        for (path, header) in directories.into_iter().rev() {
            let file = File::from(openat(dir, &path, flags, Mode::empty())?);
            metadata(&file, &header, &mut changed_owner)?;
        }
    }
    if changed_owner {
        eprintln!(
            "Sandport restored files with the current user's ownership. Check permissions before starting workloads"
        );
    }
    Ok(())
}

pub fn verify(archive: &Path) -> io::Result<()> {
    read_archive(archive, None)
}

pub fn restore(dir: &Path, archive: &Path) -> io::Result<()> {
    if fs::read_dir(dir)?.next().is_some() {
        return Err(Error::other(
            "Restore requires a new or empty data directory",
        ));
    }
    let parent = dir.parent().ok_or_else(invalid)?;
    let stage = tempfile::Builder::new()
        .permissions(Permissions::from_mode(0o700))
        .tempdir_in(parent)?;
    let lock = File::open(stage.path())?;
    lock.try_lock().map_err(Error::other)?;
    read_archive(archive, Some(&lock))?;
    store::verify(stage.path())?;
    lock.sync_all()?;
    // POSIX rename can only replace an empty destination directory, even if a writer raced us.
    fs::rename(stage.path(), dir)?;
    let _ = stage.keep();
    File::open(parent)?.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Sandbox, store::Sqlite};
    use std::os::unix::fs::symlink;

    #[test]
    fn round_trip_includes_database_workspaces_volume_history_and_templates() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let dest = dir.path().join("dest");
        fs::create_dir(&dest).unwrap();
        let store = Sqlite::open(&src, "local").unwrap();
        let mut b = Sandbox::default();
        b.id = format!("sbx_{}", crate::id());
        b.backend = "local".into();
        b.state = "stopped".into();
        store.save(&b).unwrap();
        drop(store);

        let workspace = format!("boxes/{}/workspace", b.id);
        let name = format!("{}/{}", workspace, "a".repeat(220));
        for path in [&workspace, "volumes/code/history/v1", "templates", "live"] {
            fs::create_dir_all(src.join(path)).unwrap();
        }
        fs::write(src.join(&name), b"script").unwrap();
        fs::set_permissions(src.join(&name), Permissions::from_mode(0o750)).unwrap();
        fs::write(src.join("templates/build.json"), b"{}").unwrap();
        fs::write(src.join("volumes/code/history/v1/file"), b"old").unwrap();
        symlink("/", src.join("live/mount")).unwrap();
        fs::write(src.join("unrelated"), b"do not include").unwrap();
        let archive = dir.path().join("snapshot.tar");
        create(&src, &archive).unwrap();
        assert_eq!(archive.metadata().unwrap().mode() & 0o077, 0);
        verify(&archive).unwrap();
        restore(&dest, &archive).unwrap();
        assert_eq!(dest.metadata().unwrap().mode() & 0o777, 0o700);
        assert_eq!(fs::read(dest.join(&name)).unwrap(), b"script");
        assert_eq!(dest.join(name).metadata().unwrap().mode() & 0o777, 0o750);
        assert_eq!(fs::read(dest.join("templates/build.json")).unwrap(), b"{}");
        assert_eq!(
            fs::read(dest.join("volumes/code/history/v1/file")).unwrap(),
            b"old"
        );
        assert!(!dest.join("live").exists() && !dest.join("unrelated").exists());
        let reopened = Sqlite::open(&dest, "local").unwrap();
        assert_eq!(reopened.load().unwrap()[0].id, b.id);
    }

    #[test]
    fn deleted_data_that_waits_for_its_removal_is_left_out() {
        let dir = tempfile::tempdir().unwrap();
        let [src, dest] = ["src", "dest"].map(|name| dir.path().join(name));
        fs::create_dir(&dest).unwrap();
        drop(Sqlite::open(&src, "local").unwrap());
        let gone = ["boxes/.tmpA", "volumes/.tmpB", "volumes/code/.tmpC"];
        let kept = ["boxes/sbx_1/.tmpD", "volumes/code/vol_1/.tmpE"];
        for path in gone.iter().chain(&kept) {
            fs::create_dir_all(src.join(path)).unwrap();
            fs::write(src.join(path).join("file"), b"data").unwrap();
        }
        // Files of another user can be unreadable. They must not stop the backup.
        for path in gone {
            fs::set_permissions(src.join(path), Permissions::from_mode(0o0)).unwrap();
        }
        let archive = dir.path().join("snapshot.tar");
        create(&src, &archive).unwrap();
        for path in gone {
            fs::set_permissions(src.join(path), Permissions::from_mode(0o700)).unwrap();
        }
        restore(&dest, &archive).unwrap();
        assert!(gone.iter().all(|path| !dest.join(path).exists()));
        assert!(
            kept.iter()
                .all(|path| dest.join(path).join("file").exists())
        );
    }

    #[test]
    fn files_dated_before_1970_can_be_restored() {
        let dir = tempfile::tempdir().unwrap();
        let (src, dest) = (dir.path().join("src"), dir.path().join("dest"));
        fs::create_dir_all(src.join("volumes/old")).unwrap();
        fs::create_dir(&dest).unwrap();
        fs::write(src.join("volumes/old/file"), b"data").unwrap();
        let time = UNIX_EPOCH - Duration::from_secs(86_400);
        for path in ["volumes/old/file", "volumes/old"] {
            let file = File::open(src.join(path)).unwrap();
            file.set_modified(time).unwrap();
        }
        let archive = dir.path().join("snapshot.tar");
        create(&src, &archive).unwrap();
        verify(&archive).unwrap();
        restore(&dest, &archive).unwrap();
        for path in ["volumes/old/file", "volumes/old"] {
            let meta = dest.join(path).metadata().unwrap();
            assert_eq!(meta.modified().unwrap(), time);
        }
    }

    #[test]
    fn longest_archived_path_can_be_restored() {
        let dir = tempfile::tempdir().unwrap();
        let (src, dest) = (dir.path().join("src"), dir.path().join("dest"));
        fs::create_dir_all(src.join("volumes")).unwrap();
        fs::create_dir(&dest).unwrap();
        // The archive accepts 4095 bytes. The staging directory's own path must not count.
        let folder = "d".repeat(200);
        let mut path = PathBuf::from("volumes");
        let root = File::open(&src).unwrap();
        for _ in 0..20 {
            path.push(&folder);
            mkdirat(&root, &path, Mode::RWXU).unwrap();
        }
        path.push("f".repeat(4094 - path.as_os_str().len()));
        let flags = OFlags::CREATE | OFlags::WRONLY;
        let file = openat(&root, &path, flags, Mode::RUSR | Mode::WUSR).unwrap();
        File::from(file).write_all(b"deep").unwrap();
        let archive = dir.path().join("snapshot.tar");
        create(&src, &archive).unwrap();
        verify(&archive).unwrap();
        restore(&dest, &archive).unwrap();
        let root = File::open(&dest).unwrap();
        let file = openat(&root, &path, OFlags::RDONLY, Mode::empty()).unwrap();
        assert_eq!(io::read_to_string(File::from(file)).unwrap(), "deep");
    }

    #[test]
    fn backup_names_a_path_that_is_too_deep() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let path = format!("volumes{}", "/d".repeat(256));
        fs::create_dir_all(src.join(&path)).unwrap();
        let err = create(&src, &dir.path().join("snapshot.tar")).unwrap_err();
        assert!(err.to_string().ends_with(&format!("depth: {path}")));
    }

    #[test]
    fn corrupted_truncated_or_extended_archives_leave_destination_untouched() {
        let src = tempfile::tempdir().unwrap();
        let dest = tempfile::tempdir().unwrap();
        let files = tempfile::tempdir().unwrap();
        fs::create_dir(src.path().join("boxes")).unwrap();
        fs::write(src.path().join("boxes/data"), b"contents").unwrap();
        let archive = files.path().join("snapshot.tar");
        create(src.path(), &archive).unwrap();
        let original = fs::read(&archive).unwrap();
        let mut corrupt = original.clone();
        corrupt[2048] ^= 1;
        let mut extra = original.clone();
        extra.push(0);
        for bytes in [&corrupt[..], &original[..original.len() - 1], &extra] {
            fs::write(&archive, bytes).unwrap();
            assert!(verify(&archive).is_err());
            assert!(restore(dest.path(), &archive).is_err());
            assert!(fs::read_dir(dest.path()).unwrap().next().is_none());
        }
    }

    #[test]
    fn cannot_clobber_files_or_follow_guest_links() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let archive = dir.path().join("backup.tar");
        fs::create_dir_all(src.join("boxes")).unwrap();
        symlink("/", src.join("boxes/link")).unwrap();
        assert!(create(&src, &archive).is_err());
        assert!(!archive.exists());
        fs::remove_file(src.join("boxes/link")).unwrap();
        assert!(create(&src, &src.join("boxes/out.tar")).is_err());
        create(&src, &archive).unwrap();
        assert!(create(&src, &archive).is_err());
        assert!(restore(&src, &archive).is_err());
        assert!(src.join("boxes").is_dir());
    }

    #[test]
    fn checksum_alone_cannot_authorize_traversal_or_links() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("backup.tar");
        let dest = dir.path().join("dest");
        fs::create_dir(&dest).unwrap();
        for (path, kind) in [
            ("boxes/../../outside", tar::EntryType::Regular),
            ("boxes/link", tar::EntryType::Symlink),
            ("live", tar::EntryType::Directory),
        ] {
            let mut tar = Builder::new(Checked(Vec::new(), Sha256::new()));
            let mut header = Header::new_gnu();
            header.set_entry_type(kind);
            header.as_mut_bytes()[..path.len()].copy_from_slice(path.as_bytes());
            header.set_size(0);
            header.set_cksum();
            tar.append(&header, io::empty()).unwrap();
            let Checked(data, hash) = tar.into_inner().unwrap();
            let mut out = File::create(&archive).unwrap();
            out.write_all(&manifest(hash).unwrap()).unwrap();
            out.write_all(&data).unwrap();
            assert!(verify(&archive).is_err());
            assert!(restore(&dest, &archive).is_err());
            assert!(!dir.path().join("outside").exists());
        }
    }
}
