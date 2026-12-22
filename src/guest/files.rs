use super::{FILE_LIMIT, Operation, is_root};
use crate::{ApiError, Result, err};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::{
    fs::{self, DirBuilder, File, Metadata, Permissions},
    io::{self, ErrorKind, Read, Seek, SeekFrom, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::Path,
};

pub(super) const ENTRY_LIMIT: usize = 10_000;

pub(super) fn file_error(error: io::Error) -> ApiError {
    match error.kind() {
        ErrorKind::NotFound => err(404, "file_not_found", "File not found"),
        ErrorKind::PermissionDenied => err(403, "permission_denied", "Permission denied"),
        ErrorKind::FileTooLarge => err(
            413,
            "file_too_large",
            "Maximum file size is 16 MiB, maximum directory size is 10000 entries",
        ),
        _ => err(400, "file_error", &error.to_string()),
    }
}

fn entry(path: &Path, meta: &Metadata) -> Value {
    json!({
        "name": path.file_name().unwrap_or(path.as_os_str()).to_string_lossy(),
        "size": meta.len(), "is_dir": meta.is_dir(),
        "mode": meta.mode() & 0o7777, "mtime": meta.mtime(),
    })
}

fn list(path: &Path) -> io::Result<Value> {
    let mut entries = Vec::new();
    for item in fs::read_dir(path)? {
        if entries.len() == ENTRY_LIMIT {
            return Err(ErrorKind::FileTooLarge.into());
        }
        let item = item?;
        entries.push(entry(&item.path(), &item.metadata()?));
    }
    Ok(Value::Array(entries))
}

fn regular(meta: &Metadata) -> io::Result<()> {
    if !meta.is_file() {
        return Err(io::Error::other("Expected a regular file"));
    }
    Ok(())
}

fn read(req: &Operation) -> io::Result<Value> {
    let mut file = File::options()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(&req.path)?;
    let meta = file.metadata()?;
    regular(&meta)?;
    if req.offset != 0 {
        file.seek(SeekFrom::Start(req.offset))?;
    }
    let max = FILE_LIMIT as u64;
    let limit = if req.limit == 0 {
        max + 1
    } else {
        req.limit.min(max + 1)
    };
    let mut data = Vec::new();
    file.take(limit).read_to_end(&mut data)?;
    if data.len() > FILE_LIMIT {
        return Err(ErrorKind::FileTooLarge.into());
    }
    let mut reply = json!({"Status": 200, "Body": null, "Total": meta.len()});
    reply["Data"] = Value::String(STANDARD.encode(data));
    Ok(reply)
}

pub(super) fn atomic_write(path: &Path, data: &[u8], mode: u32) -> io::Result<()> {
    let temp = tempfile::NamedTempFile::new_in(path.parent().ok_or(ErrorKind::InvalidInput)?)?;
    temp.as_file().write_all(data)?;
    temp.as_file()
        .set_permissions(Permissions::from_mode(mode))?;
    temp.persist(path).map_err(|e| e.error)?;
    Ok(())
}

fn write(path: &Path, req: &Operation) -> io::Result<Value> {
    let data = STANDARD
        .decode(req.data.as_deref().unwrap_or_default())
        .map_err(io::Error::other)?;
    if data.len() > FILE_LIMIT {
        return Err(ErrorKind::FileTooLarge.into());
    }
    let mut mode = 0o644;
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            regular(&meta)?;
            mode = meta.mode() & 0o7777;
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    if req.mode != 0 {
        mode = u32::from(req.mode) & 0o7777;
    }
    let parent = path.parent().ok_or(ErrorKind::InvalidInput)?;
    DirBuilder::new()
        .recursive(true)
        .mode(0o755)
        .create(parent)?;
    if req.op == "atomic" {
        atomic_write(path, &data, mode)?;
    } else {
        let mut file = File::options()
            .create(true)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY)
            .open(path)?;
        // Check the opened descriptor before truncation in case the path changed.
        regular(&file.metadata()?)?;
        file.set_len(0)?;
        file.write_all(&data)?;
        file.set_permissions(Permissions::from_mode(mode))?;
    }
    Ok(json!({"ok": true, "size": data.len(), "bytes": data.len(), "mode": mode}))
}

fn delete(path: &Path, recurse: bool) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if !meta.is_dir() => fs::remove_file(path),
        Ok(_) if recurse => fs::remove_dir_all(path),
        Ok(_) => fs::remove_dir(path),
        Err(e) if recurse && e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

pub(super) fn run(req: &Operation) -> Result<Value> {
    let path = match req.path.as_str() {
        "" if req.op == "list" => Path::new("."),
        "" => return Err(err(400, "invalid_request", "Missing file path")),
        name => Path::new(name),
    };
    let mut body = json!({"ok": true});
    match req.op.as_str() {
        "get" => return read(req).map_err(file_error),
        "put" | "atomic" => body = write(path, req).map_err(file_error)?,
        "stat" => {
            body = entry(path, &fs::metadata(path).map_err(file_error)?);
            body["ok"] = Value::Bool(true);
        }
        "list" => body["entries"] = list(path).map_err(file_error)?,
        "mkdir" => {
            let mode = if req.mode == 0 {
                0o755
            } else {
                u32::from(req.mode) & 0o777
            };
            DirBuilder::new()
                .recursive(true)
                .mode(mode)
                .create(path)
                .map_err(file_error)?;
        }
        "delete" => {
            if is_root(&req.path) {
                return Err(err(400, "invalid_path", "Cannot remove the guest root"));
            }
            delete(path, req.recurse).map_err(file_error)?;
        }
        _ => return Err(err(400, "invalid_request", "Unknown operation")),
    }
    let mut reply = json!({"Status": 200, "Data": null, "Total": 0});
    reply["Body"] = body;
    Ok(reply)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn request(op: &str, path: &Path) -> Operation {
        Operation {
            op: op.into(),
            path: path.to_str().unwrap().into(),
            ..Default::default()
        }
    }

    #[test]
    fn atomic_replace_preserves_permissions_and_binary_ranges() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/file");
        let mut req = request("put", &path);
        req.mode = 0o10600;
        req.data = Some(STANDARD.encode("old"));
        run(&req).unwrap();
        let old = File::open(&path).unwrap();
        req.op = "atomic".into();
        req.mode = 0;
        req.data = Some(STANDARD.encode([1, 0, 255, 2]));
        assert_eq!(run(&req).unwrap()["Body"]["bytes"], 4);
        assert_ne!(
            old.metadata().unwrap().ino(),
            path.metadata().unwrap().ino()
        );
        let mut get = request("get", &path);
        get.offset = 1;
        get.limit = 2;
        let reply = run(&get).unwrap();
        assert_eq!(reply["Data"], "AP8=");
        assert_eq!(reply["Total"], 4);
        get.offset = 10;
        assert_eq!(run(&get).unwrap()["Data"], "");
        assert_eq!(run(&request("stat", &path)).unwrap()["Body"]["mode"], 0o600);
        req.mode = 0o10000;
        run(&req).unwrap();
        assert_eq!(path.metadata().unwrap().mode() & 0o7777, 0);
    }

    #[test]
    fn reads_are_bounded_even_for_large_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("large");
        File::create(&path)
            .unwrap()
            .set_len(FILE_LIMIT as u64 + 1)
            .unwrap();
        let mut get = request("get", &path);
        assert_eq!(run(&get).unwrap_err().status, 413);
        get.limit = 2;
        assert_eq!(run(&get).unwrap()["Data"], "AAA=");
    }

    #[test]
    fn special_files_and_recursive_deletion() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("sub");
        run(&request("mkdir", &sub)).unwrap();
        let fifo = sub.join("fifo");
        rustix::fs::mkfifoat(rustix::fs::CWD, &fifo, rustix::fs::Mode::RUSR).unwrap();
        let target = dir.path().join("target");
        fs::write(&target, b"preserve").unwrap();
        let link = sub.join("link");
        symlink(&target, &link).unwrap();
        for op in ["put", "atomic"] {
            assert_eq!(run(&request(op, &link)).unwrap_err().status, 400);
            assert_eq!(run(&request(op, &fifo)).unwrap_err().status, 400);
        }
        assert_eq!(run(&request("get", &fifo)).unwrap_err().status, 400);
        let listing = run(&request("list", &sub)).unwrap();
        assert_eq!(listing["Body"]["entries"].as_array().unwrap().len(), 2);
        let mut remove = request("delete", &sub);
        assert!(run(&remove).is_err());
        remove.recurse = true;
        run(&remove).unwrap();
        run(&remove).unwrap();
        assert_eq!(run(&request("stat", &fifo)).unwrap_err().status, 404);
        assert_eq!(fs::read(&target).unwrap(), b"preserve");
    }
}
