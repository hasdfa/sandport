use super::*;
use axum::http::HeaderMap;
use std::io::Read;
use writes::{Transaction, attributes, check_target, metadata};

pub(super) const BLOCK: u64 = 1 << 20;
pub(super) const MAX_BYTES: u64 = 1 << 30;
const MAX_UPLOADS: usize = 16;
const MAX_ITEMS: usize = 10_000;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Part {
    path: String,
    size: u64,
    blocks: Vec<String>,
    mode: Option<u32>,
    mtime: Option<u64>,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Plan {
    overwrite: bool,
    files: Vec<Part>,
    dirs: Vec<String>,
    removes: Vec<String>,
    base_id: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct Reservation {
    created_at: DateTime<Utc>,
    expires_at: DateTime<Utc>,
    reserved_bytes: u64,
    upload_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Commit {
    base_id: Option<String>,
}

fn invalid_block() -> ApiError {
    err(
        400,
        "invalid_block",
        "Block size or SHA-256 does not match the plan",
    )
}
fn missing_upload() -> ApiError {
    err(404, "upload_not_found", "Upload is missing or expired")
}
fn head_moved() -> ApiError {
    err(409, "head_moved", "Volume head has changed")
}
fn valid_hex(s: &str, n: usize) -> bool {
    s.len() == n
        && s.bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}
fn valid_upload(s: &str) -> bool {
    s.strip_prefix("upl_").is_some_and(|id| valid_hex(id, 32))
}

impl Plan {
    fn validate(&self, v: &Volume) -> Result<BTreeMap<String, u64>> {
        let count = self.files.len() + self.dirs.len() + self.removes.len();
        if !(1..=MAX_ITEMS).contains(&count) {
            return Err(invalid());
        }
        let mut paths = BTreeMap::new();
        let mut blocks = BTreeMap::new();
        let mut size = 0u64;
        let mut replaced = 0u64;
        for f in &self.files {
            let path = file_path(&f.path)?;
            if paths.insert(path, false).is_some() {
                return Err(invalid_path());
            }
            size = size.saturating_add(f.size);
            if size > MAX_BYTES {
                return Err(err(413, "file_too_large", "Maximum batch size is 1 GiB"));
            }
            if f.mode.is_some_and(|m| m == 0 || m > 0o777)
                || f.blocks.len() as u64 != f.size.div_ceil(BLOCK)
            {
                return Err(invalid());
            }
            for (i, sha) in f.blocks.iter().enumerate() {
                let length = (f.size - i as u64 * BLOCK).min(BLOCK);
                if !valid_hex(sha, 64)
                    || blocks
                        .insert(sha.clone(), length)
                        .is_some_and(|old| old != length)
                {
                    return Err(invalid_block());
                }
            }
            replaced = replaced.saturating_add(check_target(&v.root, path, self.overwrite)?);
        }
        for dir in &self.dirs {
            let path = file_path(dir)?;
            if paths.insert(path, true).is_some()
                || metadata(&v.root, path)?.is_some_and(|m| !m.is_dir())
            {
                return Err(invalid_path());
            }
        }
        for remove in &self.removes {
            let path = file_path(remove)?;
            if paths.insert(path, false).is_some() {
                return Err(invalid_path());
            }
            let meta = metadata(&v.root, path)?
                .ok_or_else(|| err(409, "path_not_found", "Removal target does not exist"))?;
            if meta.is_file() {
                replaced = replaced.saturating_add(meta.len())
            } else if meta.is_dir() && v.quota > 0 {
                let usage = history::usage(&v.root, path, &Value::Null, v.quota)?;
                replaced = replaced.saturating_add(usage["bytes"].as_u64().unwrap_or_default());
            }
        }
        for path in paths.keys() {
            for (index, _) in path.match_indices('/') {
                if paths.get(&path[..index]) == Some(&false) {
                    return Err(invalid_path());
                }
            }
        }
        v.check_quota(size, replaced)?;
        Ok(blocks)
    }
}

fn read<T: serde::de::DeserializeOwned>(dir: &Path, name: &str) -> Result<T> {
    serde_json::from_slice(&fs::read(dir.join(name))?).map_err(|_| storage_error())
}

fn checked_block(file: File, sha: &str, size: u64) -> Result<Vec<u8>> {
    let mut bytes = Vec::with_capacity(size as usize + 1);
    file.take(size + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 != size || hex::encode(Sha256::digest(&bytes)) != sha {
        return Err(invalid_block());
    }
    Ok(bytes)
}

impl Volume {
    fn pending(&self) -> Result<Vec<Reservation>> {
        let mut uploads = Vec::new();
        for entry in fs::read_dir(self.parent())? {
            let entry = entry?;
            if !entry.file_name().to_str().is_some_and(valid_upload) {
                continue;
            }
            // A crash can interrupt the removal of an upload after its reservation is gone.
            if !entry.path().join("reservation.json").try_exists()? {
                fs::remove_dir_all(entry.path())?;
                continue;
            }
            let info: Reservation = read(&entry.path(), "reservation.json")?;
            if info.expires_at <= Utc::now() {
                fs::remove_dir_all(entry.path())?;
            } else {
                uploads.push(info)
            }
        }
        Ok(uploads)
    }

    fn plan(&self, plan: Plan) -> Result<Response> {
        if let Some(base) = &plan.base_id {
            if base == "head" {
                return Err(err(404, "commit_not_found", "Expected a commit ID"));
            }
            self.commit_info(base)?;
            if self.head()?["id"] != *base {
                return Err(head_moved());
            }
        }
        let blocks = plan.validate(self)?;
        let pending = self.pending()?;
        let reserved_bytes = blocks.values().sum::<u64>();
        if pending.len() >= MAX_UPLOADS
            || pending.iter().map(|p| p.reserved_bytes).sum::<u64>() + reserved_bytes
                > 2 * MAX_BYTES
        {
            return Err(err(
                429,
                "transfer_limit_exceeded",
                "Too many blocks or uploads pending",
            ));
        }
        let created_at = Utc::now();
        let info = Reservation {
            created_at,
            expires_at: created_at + chrono::Duration::hours(1),
            reserved_bytes,
            upload_id: format!("upl_{}", id()),
        };
        let staged = tempfile::tempdir_in(self.parent())?;
        save_json(&staged.path().join("reservation.json"), &info)?;
        save_json(&staged.path().join("plan.json"), &plan)?;
        save_json(&staged.path().join("blocks.json"), &blocks)?;
        fs::rename(staged.path(), self.parent().join(&info.upload_id))?;
        let mut answer = serde_json::to_value(info)?;
        answer["missing"] = json!(blocks.keys().collect::<Vec<_>>());
        answer["codecs"] = json!([]);
        answer["removes"] = plan.removes.len().into();
        if let Some(base) = plan.base_id {
            answer["base_id"] = base.into();
        }
        Ok(Json(answer).into_response())
    }

    fn finish(&self, dir: &Path, upload: &str, request: Commit) -> Result<Response> {
        let plan: Plan = read(dir, "plan.json")?;
        if let (Some(a), Some(b)) = (&plan.base_id, &request.base_id)
            && a != b
        {
            return Err(err(
                400,
                "base_mismatch",
                "The upload names a different base",
            ));
        }
        if let Some(base) = plan.base_id.as_ref().or(request.base_id.as_ref())
            && self.head()?["id"] != *base
        {
            return Err(head_moved());
        }
        let blocks = plan.validate(self)?;
        // Assemble and re-hash the entire batch before making the first live change.
        let mut staged = Vec::with_capacity(plan.files.len());
        let mut flush = history::Flush::default();
        for part in &plan.files {
            let mut temp = NamedTempFile::new_in(dir)?;
            for sha in &part.blocks {
                let block = File::open(dir.join(sha)).map_err(|e| {
                    if e.kind() == ErrorKind::NotFound {
                        err(409, "missing_blocks", "Upload is incomplete")
                    } else {
                        e.into()
                    }
                })?;
                temp.write_all(&checked_block(block, sha, blocks[sha])?)?;
            }
            attributes(temp.as_file(), part.mode, part.mtime)?;
            flush.add(temp.as_file())?;
            staged.push(temp.into_temp_path());
        }
        flush.finish(dir)?;
        let mut tx = Transaction::new(self)?;
        for path in &plan.removes {
            tx.remove(file_path(path)?)?;
        }
        for path in &plan.dirs {
            tx.mkdir(file_path(path)?)?;
        }
        for (f, temp) in plan.files.iter().zip(staged) {
            let file = File::open(&temp)?;
            tx.put(
                file_path(&f.path)?,
                NamedTempFile::from_parts(file, temp),
                plan.overwrite,
            )?;
        }
        let answer = tx.commit(
            plan.files.len() + plan.dirs.len(),
            plan.removes.len(),
            Some(upload),
        )?;
        let _ = fs::remove_dir_all(dir);
        Ok(Json(answer).into_response())
    }

    pub(super) fn upload(
        &self,
        method: &str,
        action: &str,
        body: Value,
        file: Option<NamedTempFile>,
        headers: &HeaderMap,
    ) -> Result<Response> {
        let suffix = action
            .strip_prefix("/files/upload")
            .ok_or_else(invalid_path)?;
        if suffix.is_empty() {
            return match method {
                "POST" => self.plan(serde_json::from_value(body)?),
                "GET" => Ok(Json(json!({"uploads":self.pending()?})).into_response()),
                _ => Err(unsupported()),
            };
        }
        let parts: Vec<_> = suffix[1..].split('/').collect();
        let upload = parts[0];
        if !valid_upload(upload) {
            return Err(missing_upload());
        }
        let dir = self.parent().join(upload);
        if method == "POST"
            && matches!(parts.as_slice(), [_, "commit"])
            && let Some(commit) = self.uploaded(upload)?
        {
            return Ok(Json(writes::result(&commit)).into_response());
        }
        if !dir.try_exists()? {
            return Err(missing_upload());
        }
        let info: Reservation = read(&dir, "reservation.json")?;
        if info.expires_at <= Utc::now() {
            fs::remove_dir_all(&dir)?;
            return Err(missing_upload());
        }
        match (method, parts.as_slice()) {
            ("DELETE", [_]) => {
                fs::remove_dir_all(dir)?;
                Ok(Json(json!({"upload_id":upload,"cancelled":true})).into_response())
            }
            ("PUT", [_, "blocks", sha]) => {
                if !valid_hex(sha, 64)
                    || headers.get("x-pt-block-codec").is_some_and(|h| h != "raw")
                {
                    return Err(invalid_block());
                }
                let blocks: BTreeMap<String, u64> = read(&dir, "blocks.json")?;
                let size = blocks.get(*sha).ok_or_else(invalid_block)?;
                let temp = file.ok_or_else(invalid_block)?;
                checked_block(temp.reopen()?, sha, *size)?;
                temp.persist(dir.join(*sha)).map_err(|e| e.error)?;
                Ok(StatusCode::NO_CONTENT.into_response())
            }
            ("POST", [_, "commit"]) => self.finish(&dir, upload, serde_json::from_value(body)?),
            _ => Err(unsupported()),
        }
    }
}
