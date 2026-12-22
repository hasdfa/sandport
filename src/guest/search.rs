use super::{
    FILE_LIMIT, Operation,
    files::{ENTRY_LIMIT, atomic_write, file_error},
};
use crate::{ApiError, Result, err, query, read_json};
use axum::extract::Request;
use regex::{Regex, RegexBuilder};
use rustix::fs::{CWD, Mode, OFlags, ResolveFlags, openat2};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    ffi::CString,
    fs::{self, File, Metadata},
    io::{self, Read},
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    path::{Component, Path, PathBuf},
};

const OUTPUT_LIMIT: usize = 1 << 20;
const SCAN_LIMIT: usize = 64 << 20;

fn invalid() -> ApiError {
    err(
        400,
        "invalid_search",
        "Invalid path, pattern or search limits",
    )
}

fn validate(op: Operation) -> Result<Operation> {
    let path = Path::new(&op.path);
    if op.path.is_empty()
        || op.path.contains('\0')
        || path.components().any(|c| c == Component::ParentDir)
        || path == Path::new("/")
        || ["/proc", "/dev", "/sys"]
            .iter()
            .any(|name| path.starts_with(name))
        || (op.op != "watch" && op.pattern.is_empty())
        || op.pattern.contains('\0')
        || op.pattern.len() > 4096
        || op.glob.contains('\0')
        || op.glob.len() > 4096
    {
        return Err(invalid());
    }
    Ok(op)
}

pub(super) fn operation(req: Request, action: &str) -> Result<Operation> {
    let mut q = query(&req);
    let mut op = Operation {
        op: action.into(),
        path: q.remove("path").unwrap_or_else(|| ".".into()),
        pattern: q.remove("pattern").unwrap_or_else(|| {
            if action == "find" {
                "*".into()
            } else {
                String::new()
            }
        }),
        ..Default::default()
    };
    let number = |name, default, min, max| -> Result<u64> {
        q.get(name).map_or(Ok(default), |s| {
            s.parse()
                .ok()
                .filter(|n| (min..=max).contains(n))
                .ok_or_else(invalid)
        })
    };
    if action == "watch" {
        op.interval_ms = number("interval_ms", 1000, 100, 60_000)?;
        op.timeout_ms = number("max_seconds", 300, 1, 300)? * 1000;
    } else {
        op.limit = number("max", 1000, 1, ENTRY_LIMIT as u64)?;
    }
    validate(op)
}

#[derive(Deserialize)]
struct Replace {
    path: String,
    find: String,
    replace: String,
    glob: Option<String>,
}

pub(super) async fn replace_operation(req: Request) -> Result<Operation> {
    let input: Replace = read_json(req, false).await?;
    validate(Operation {
        op: "replace".into(),
        path: input.path,
        pattern: input.find,
        replace: input.replace,
        glob: input.glob.unwrap_or_else(|| "*".into()),
        ..Default::default()
    })
}

#[derive(PartialEq, Eq)]
pub(super) struct Entry {
    pub kind: &'static str,
    pub ts: i64,
    nanos: i64,
    ino: u64,
    size: u64,
}

impl From<&Metadata> for Entry {
    fn from(m: &Metadata) -> Self {
        let kind = if m.is_file() {
            "file"
        } else if m.is_dir() {
            "dir"
        } else if m.is_symlink() {
            "link"
        } else {
            "other"
        };
        Self {
            kind,
            ts: m.mtime(),
            nanos: m.mtime_nsec(),
            ino: m.ino(),
            size: m.len(),
        }
    }
}

pub(super) type Snapshot = BTreeMap<PathBuf, Entry>;

// Pin the directory or file before use. Another guest process may swap any component.
fn pin(path: &Path) -> io::Result<File> {
    let path = if path.as_os_str().is_empty() {
        Path::new(".")
    } else {
        path
    };
    Ok(openat2(
        CWD,
        path,
        OFlags::PATH | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS,
    )?
    .into())
}

fn pinned(file: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

pub(super) fn snapshot(path: &Path, watch: bool) -> io::Result<Snapshot> {
    let mut entries = BTreeMap::new();
    let root = pin(path)?.metadata()?;
    if !root.is_dir() {
        if watch || !root.is_file() {
            return Err(io::Error::other("Expected a directory or regular file"));
        }
        entries.insert(path.to_owned(), Entry::from(&root));
        return Ok(entries);
    }
    let mut dirs = vec![path.to_owned()];
    let mut path_bytes = 0;
    while let Some(dir) = dirs.pop() {
        let fd = match pin(&dir) {
            Err(e) if e.kind() == io::ErrorKind::NotFound && dir != path => continue,
            result => result?,
        };
        for item in fs::read_dir(pinned(&fd))? {
            let item = item?;
            let name = dir.join(item.file_name());
            path_bytes += name.as_os_str().len();
            if entries.len() >= ENTRY_LIMIT || path_bytes > 4 << 20 {
                return Err(io::ErrorKind::FileTooLarge.into());
            }
            let meta = match item.metadata() {
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                result => result?,
            };
            if meta.is_dir() {
                dirs.push(name.clone());
            }
            entries.insert(name, Entry::from(&meta));
        }
    }
    Ok(entries)
}

fn too_large() -> ApiError {
    err(
        413,
        "search_too_large",
        "File search or replacement exceeded size limits",
    )
}

fn text(path: &Path, scanned: &mut usize) -> io::Result<Option<(String, Metadata)>> {
    let fd = pin(path)?;
    let meta = fd.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::other("Expected a regular file"));
    }
    let limit = FILE_LIMIT.min(SCAN_LIMIT - *scanned);
    if meta.len() > limit as u64 {
        return Err(io::ErrorKind::FileTooLarge.into());
    }
    let mut data = Vec::new();
    File::open(pinned(&fd))?
        .take(limit as u64 + 1)
        .read_to_end(&mut data)?;
    if data.len() > limit {
        return Err(io::ErrorKind::FileTooLarge.into());
    }
    *scanned += data.len();
    Ok(String::from_utf8(data)
        .ok()
        .filter(|s| !s.contains('\0'))
        .map(|s| (s, meta)))
}

fn append(out: &mut String, s: &str) -> Result<()> {
    if out.len() + s.len() > FILE_LIMIT {
        return Err(too_large());
    }
    out.push_str(s);
    Ok(())
}

fn replace(data: &str, regex: &Regex, replacement: &str, budget: &mut usize) -> Result<String> {
    let mut out = String::new();
    for line in data.split_inclusive('\n') {
        let content = line.strip_suffix('\n').unwrap_or(line);
        let mut start = 0;
        for captures in regex.captures_iter(content) {
            // Even a long sequence of empty backreferences can produce no bytes.
            *budget = budget
                .checked_sub(replacement.len())
                .ok_or_else(too_large)?;
            let matched = captures.get(0).unwrap();
            append(&mut out, &content[start..matched.start()])?;
            start = matched.end();
            // sed replacement strings use & and \1…\9, with a literal dollar sign.
            let mut chars = replacement.chars();
            while let Some(c) = chars.next() {
                let mut buf = [0; 4];
                let value = match c {
                    '&' => matched.as_str(),
                    '\\' => match chars.next().ok_or_else(invalid)? {
                        n @ '0'..='9' => {
                            let index = (n as u8 - b'0') as usize;
                            if index >= captures.len() {
                                return Err(invalid());
                            }
                            captures.get(index).map_or("", |m| m.as_str())
                        }
                        'n' => "\n",
                        't' => "\t",
                        'r' => "\r",
                        other => other.encode_utf8(&mut buf),
                    },
                    other => other.encode_utf8(&mut buf),
                };
                append(&mut out, value)?;
            }
        }
        append(&mut out, &line[start..])?;
    }
    Ok(out)
}

fn store(path: &Path, data: &str, meta: &Metadata) -> io::Result<()> {
    let dir = pin(path.parent().ok_or(io::ErrorKind::InvalidInput)?)?;
    let target = pinned(&dir).join(path.file_name().ok_or(io::ErrorKind::InvalidInput)?);
    let current = fs::symlink_metadata(&target)?;
    if !current.is_file()
        || current.dev() != meta.dev()
        || Entry::from(&current) != Entry::from(meta)
    {
        return Err(io::Error::other("File changed during replacement"));
    }
    atomic_write(&target, data.as_bytes(), meta.mode() & 0o777)
}

pub(super) fn run(req: &Operation) -> Result<Value> {
    let glob = CString::new(if req.op == "find" {
        req.pattern.as_str()
    } else {
        req.glob.as_str()
    })
    .map_err(|_| invalid())?;
    let regex = if req.op == "find" {
        None
    } else {
        Some(
            RegexBuilder::new(&req.pattern)
                .size_limit(2 << 20)
                .build()
                .map_err(|_| invalid())?,
        )
    };
    let mut results = Vec::new();
    let mut scanned = 0;
    let mut written = 0;
    let mut budget = SCAN_LIMIT;
    let mut output = 0;
    let mut push = |line: String| -> Result<bool> {
        output += line.len();
        if output > OUTPUT_LIMIT {
            return Err(too_large());
        }
        results.push(line);
        Ok(results.len() >= req.limit as usize)
    };
    let entries = snapshot(Path::new(&req.path), false).map_err(file_error)?;
    'files: for (path, entry) in entries {
        if entry.kind != "file" {
            continue;
        }
        if req.op != "grep" {
            let name = CString::new(path.file_name().unwrap().as_encoded_bytes())
                .map_err(|_| invalid())?;
            // SAFETY: both C strings live across fnmatch and are NUL-terminated.
            if unsafe { libc::fnmatch(glob.as_ptr(), name.as_ptr(), 0) } != 0 {
                continue;
            }
        }
        let Some(regex) = &regex else {
            if push(path.to_string_lossy().into_owned())? {
                break;
            }
            continue;
        };
        let Some((data, meta)) = text(&path, &mut scanned).map_err(file_error)? else {
            continue;
        };
        if req.op == "replace" {
            let updated = replace(&data, regex, &req.replace, &mut budget)?;
            if updated != data {
                written += updated.len();
                if written > SCAN_LIMIT {
                    return Err(too_large());
                }
                store(&path, &updated, &meta).map_err(file_error)?;
            }
        } else {
            for (i, line) in data.lines().enumerate() {
                if regex.is_match(line) && push(format!("{}:{}:{line}", path.display(), i + 1))? {
                    break 'files;
                }
            }
        }
    }
    let body = match req.op.as_str() {
        "find" => json!({"ok":true, "matches":results}),
        "grep" => json!({"ok":true, "lines":results}),
        _ => json!({"ok":true, "stdout":"", "stderr":""}),
    };
    Ok(json!({"Status":200, "Body":body, "Data":null, "Total":0}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn bounded_replacements_keep_line_endings_and_literal_dollars() {
        let regex = Regex::new(r"^([a-z]+)([0-9])").unwrap();
        let mut budget = 100;
        assert_eq!(
            replace("x1 y2\nz3", &regex, r"$\2\1 \&", &mut budget).unwrap(),
            "$1x & y2\n$3z &"
        );
        assert_eq!(
            replace("x1", &regex, r"\3", &mut budget)
                .unwrap_err()
                .status,
            400
        );
        assert_eq!(
            replace("x1", &regex, "abc", &mut 2).unwrap_err().status,
            413
        );
        let data = "a".repeat(FILE_LIMIT / 2 + 1);
        assert_eq!(
            replace(&data, &Regex::new("a+").unwrap(), "&&", &mut budget)
                .unwrap_err()
                .status,
            413
        );
    }

    #[test]
    fn output_limit_and_linked_parents() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("f");
        fs::write(&file, vec![b'x'; OUTPUT_LIMIT]).unwrap();
        let mut op = Operation {
            op: "grep".into(),
            path: file.to_str().unwrap().into(),
            pattern: "x".into(),
            limit: 1,
            ..Default::default()
        };
        assert_eq!(run(&op).unwrap_err().status, 413);
        let link = tmp.path().join("link");
        symlink(tmp.path(), &link).unwrap();
        op.path = link.join("f").to_str().unwrap().into();
        assert_eq!(run(&op).unwrap_err().status, 400);
        op.op = "replace".into();
        op.glob = "*".into();
        assert_eq!(run(&op).unwrap_err().status, 400);
        assert_eq!(fs::metadata(file).unwrap().len(), OUTPUT_LIMIT as u64);
    }
}
