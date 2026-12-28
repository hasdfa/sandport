use crate::{
    Config, Result, body_error, docker, equal, err, header, id, query, read_json, save_json,
    unsupported,
};
use axum::{
    Json,
    extract::Request,
    http::{Method, StatusCode},
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Utc};
use flate2::read::MultiGzDecoder;
use futures_util::StreamExt;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::{self, Read, Seek},
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, FileExt},
    },
    path::{Component, Path, PathBuf},
    process::Stdio,
    sync::{
        Arc, LazyLock,
        atomic::{AtomicU32, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::AsyncWriteExt,
    sync::{Mutex, Semaphore, watch},
    task::JoinHandle,
    time::{sleep, timeout},
};
use tokio_util::sync::CancellationToken;

const MAX_UPLOAD: u64 = 1 << 30;
const MAX_EXPANDED: u64 = 4 << 30;
const DEADLINE: Duration = Duration::from_secs(600);
const WORK_PREFIX: &str = ".build-";
const MAX_PRESIGNED: usize = 256;
const MAX_STARTED: usize = 4;
const MAX_AGE: Duration = Duration::from_secs(900);
static NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new("^[a-z0-9][a-z0-9._-]{0,127}$").unwrap());

#[derive(Clone, Serialize, Deserialize, Default)]
pub struct Template {
    pub id: String,
    name: String,
    state: String,
    created_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub entrypoint: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    build_logs: String,
    #[serde(default, rename = "default_cpu", skip_serializing_if = "is_zero")]
    pub cpu: u32,
    #[serde(default, rename = "default_ram_mb", skip_serializing_if = "is_zero")]
    pub ram: u32,
    #[serde(default, rename = "default_disk_gb", skip_serializing_if = "is_zero")]
    pub disk: u32,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    source_template_id: String,
    #[serde(skip)]
    pub image: String,
}

fn is_zero(v: &u32) -> bool {
    *v == 0
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Build {
    name: String,
    context_s3_key: String,
    dockerfile: String,
    entrypoint: String,
    default_cpu: u32,
    default_ram_mb: u32,
    default_disk_gb: u32,
    region: String,
}

#[derive(Deserialize)]
struct Region {
    #[serde(default)]
    region: String,
}

#[derive(Deserialize)]
struct PatchFile {
    s3_key: String,
    guest_path: String,
    mode: Option<u16>,
}

#[derive(Deserialize)]
struct Patch {
    name: String,
    source_template_name: String,
    files: Vec<PatchFile>,
}

enum Context {
    Full(File, String),
    Layer(String, Vec<(PatchFile, File)>),
}

struct Upload {
    signature: String,
    data: Option<File>,
    // Dropping the sender stops the expiry timer and any PUT still streaming.
    cancel: watch::Sender<()>,
}

// Holds an isolated build's CPU and memory until its guest is gone.
pub struct Reservation(Arc<AtomicU32>);

impl Drop for Reservation {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

pub struct Templates {
    config: Config,
    dir: PathBuf,
    rows: Arc<Mutex<HashMap<String, Template>>>,
    uploads: Arc<Mutex<HashMap<String, Upload>>>,
    slots: Arc<Semaphore>,
    building: Arc<AtomicU32>,
    shutdown: CancellationToken,
}

async fn available(image: &str) -> bool {
    crate::backend::image_available(image).await
}

fn image_name(id: &str) -> String {
    format!("sandport-template:{}", id.trim_start_matches("tpl_"))
}

impl Templates {
    pub async fn new(c: &Config) -> Result<Self> {
        static RECORD: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"^tpl_[0-9a-f]{32}\.json$").unwrap());
        let dir = c.dir.join("templates");
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)?;
        let mut rows = HashMap::new();
        let isolated = crate::backend::container_runtime(&c.backend).is_some();
        let mut leftovers = if isolated {
            crate::backend::builder::leftovers(c).await?
        } else {
            HashSet::new()
        };
        if c.backend != "local" {
            for entry in fs::read_dir(&dir)? {
                let path = entry?.path();
                if path
                    .file_name()
                    .is_some_and(|f| f.as_bytes().starts_with(WORK_PREFIX.as_bytes()))
                {
                    fs::remove_dir_all(&path)?;
                    continue;
                }
                let Some(file) = path
                    .file_name()
                    .and_then(|f| f.to_str())
                    .filter(|f| RECORD.is_match(f))
                else {
                    continue;
                };
                let Some(mut row) = serde_json::from_slice::<Template>(&fs::read(&path)?)
                    .ok()
                    .filter(|t| format!("{}.json", t.id) == file)
                else {
                    eprintln!("{}", json!({"event":"invalid_template","file":file}));
                    continue;
                };
                row.image = image_name(&row.id);
                if row.state == "building" {
                    if isolated {
                        leftovers.insert(row.id.clone());
                    }
                    row.state = "failed".into();
                    row.build_logs = "[build failed] server restarted during build".into();
                    save_json(&path, &row)?;
                }
                row.build_logs.clear();
                rows.insert(row.id.clone(), row);
            }
        }
        if c.backend == "local" || available(&c.image).await {
            rows.insert(
                c.template.clone(),
                Template {
                    id: c.template.clone(),
                    name: c.template.clone(),
                    state: "ready".into(),
                    image: c.image.clone(),
                    created_at: Utc::now(),
                    ..Template::default()
                },
            );
        }
        let templates = Self {
            config: c.clone(),
            dir,
            rows: Arc::new(Mutex::new(rows)),
            uploads: Arc::default(),
            slots: Arc::new(Semaphore::new(2)),
            building: Arc::default(),
            shutdown: CancellationToken::new(),
        };
        for id in leftovers {
            if crate::backend::builder::cleanup(c, &id).await.is_err() {
                // One stuck guest must not stop the server. It keeps its capacity until it is gone.
                let (c, reservation) = (c.clone(), templates.reserve());
                tokio::spawn(async move {
                    let _reservation = reservation;
                    crate::backend::builder::cleanup_until_gone(&c, &id).await;
                });
            }
        }
        Ok(templates)
    }

    pub fn reserve(&self) -> Reservation {
        self.building.fetch_add(1, Ordering::Relaxed);
        Reservation(self.building.clone())
    }

    pub fn reserved(&self) -> (u64, u64) {
        let active = u64::from(self.building.load(Ordering::Relaxed));
        self.config.builder.as_ref().map_or((0, 0), |b| {
            (active * u64::from(b.cpu), active * u64::from(b.ram))
        })
    }

    pub async fn drain(&self) {
        self.shutdown.cancel();
        // Docker takes ten seconds to remove a Kata guest that is still running a build step.
        if timeout(Duration::from_secs(25), self.slots.acquire_many(2))
            .await
            .is_err()
        {
            eprintln!("{}", json!({"event":"build_drain_timeout"}));
        }
    }

    pub async fn resolve(&self, name: &str) -> Option<Template> {
        let rows = self.rows.lock().await;
        rows.get(name)
            .filter(|r| r.state == "ready")
            .or_else(|| {
                rows.values()
                    .filter(|r| r.state == "ready" && r.name == name)
                    .max_by_key(|r| r.created_at)
            })
            .cloned()
    }

    pub async fn handle(&self, req: Request) -> Result<Response> {
        let uri = req.uri().clone();
        let params = query(&req);
        let param = |key: &str| params.get(key).map(String::as_str).unwrap_or_default();
        let method = req.method().clone();
        let path: Vec<_> = uri.path().split('/').collect();
        let missing = || err(404, "template_not_found", "Template not found");
        match (method, path.as_slice()) {
            (Method::GET, ["", "v1", "templates"]) => {
                let name = param("name");
                let limit = param("limit")
                    .parse::<usize>()
                    .ok()
                    .filter(|&n| n > 0)
                    .unwrap_or(50)
                    .min(200);
                let offset = param("offset").parse::<usize>().unwrap_or(0);
                let records = self.rows.lock().await;
                let mut rows: Vec<_> = records
                    .values()
                    .filter(|r| name.is_empty() || r.name == name)
                    .collect();
                rows.sort_by_key(|r| std::cmp::Reverse(r.created_at));
                let mut page: Vec<_> = rows.into_iter().skip(offset).take(limit).cloned().collect();
                drop(records);
                for row in &mut page {
                    row.build_logs.clear();
                }
                Ok(Json(page).into_response())
            }
            (Method::GET, ["", "v1", "templates", key]) => {
                let row = self.rows.lock().await.get(*key).cloned();
                let mut row = row.ok_or_else(missing)?;
                if row.state == "failed" && row.build_logs.is_empty() {
                    let path = self.dir.join(format!("{}.json", row.id));
                    if let Ok(data) = tokio::fs::read(path).await {
                        row.build_logs = serde_json::from_slice::<Template>(&data)?.build_logs;
                    }
                }
                Ok(Json(row).into_response())
            }
            _ if self.config.backend == "local" => Err(unsupported()),
            (Method::PUT, ["", "upload", key]) => self.upload(req, key, param("signature")).await,
            (Method::POST, ["", "v1", "templates", "from-patch"]) => {
                if !self.config.builds {
                    return Err(err(501, "builds_disabled", "Template builds are disabled"));
                }
                self.start_patch(read_json(req, false).await?).await
            }
            (Method::POST, ["", "v1", "templates", "from-build", tail @ ..]) => {
                if !self.config.builds {
                    return Err(err(
                        501,
                        "builds_disabled",
                        "Docker template builds are disabled",
                    ));
                }
                match tail {
                    ["presign"] => self.presign(req).await,
                    _ => Err(unsupported()),
                }
            }
            (Method::POST, ["", "v1", "templates", key, "prepare"]) => {
                let row = self
                    .rows
                    .lock()
                    .await
                    .get(*key)
                    .cloned()
                    .ok_or_else(missing)?;
                if read_json::<Region>(req, false).await?.region != "local" {
                    return Err(err(
                        400,
                        "invalid_region",
                        "Only the local region is available",
                    ));
                }
                if row.state != "ready" || !available(&row.image).await {
                    return Err(err(
                        409,
                        "template_not_ready",
                        "Template is not available on this host",
                    ));
                }
                Ok(Json(json!({"template_id": key, "region": "local", "state":"ready", "status":"ready"})).into_response())
            }
            _ => Err(unsupported()),
        }
    }

    // Runs before the row is marked, so a refusal never hides the template. Docker itself refuses
    // to remove an image that another container starts to use after this.
    pub async fn refuse_used(&self, key: &str) -> Result<Option<Response>> {
        let row = self.rows.lock().await.get(key).cloned();
        let Some(row) = row.filter(|r| r.state == "ready" && r.id != self.config.template) else {
            return Ok(None);
        };
        let filter = format!("ancestor={}", row.image);
        let uses = docker(&["ps", "-aq", "--filter", &filter])
            .await
            .map_err(|_| err(502, "docker_error", "Cannot check template usage"))?
            .split_whitespace()
            .count();
        Ok((uses > 0).then(|| {
            (
                StatusCode::CONFLICT,
                Json(json!({
                    "code":"template_in_use", "error":"Template in use", "in_use": uses
                })),
            )
                .into_response()
        }))
    }

    // The row stays unusable while Docker works, so callers need no lock until it finishes.
    pub async fn start_delete(&self, key: &str) -> Result<JoinHandle<Result<Response>>> {
        if self.config.backend == "local" {
            return Err(unsupported());
        }
        let mut records = self.rows.lock().await;
        let row = records
            .get(key)
            .cloned()
            .ok_or_else(|| err(404, "template_not_found", "Template not found"))?;
        if records
            .values()
            .any(|other| other.state == "building" && other.source_template_id == row.id)
        {
            return Err(err(
                409,
                "template_in_use",
                "A patch is using this template",
            ));
        }
        if row.id == self.config.template {
            return Err(err(
                409,
                "template_in_use",
                "The configured template belongs to the operator",
            ));
        }
        if !matches!(row.state.as_str(), "ready" | "failed") {
            return Err(err(409, "build_in_progress", "Template is busy"));
        }
        let deleting = Template {
            state: "deleting".into(),
            ..row.clone()
        };
        records.insert(row.id.clone(), deleting);
        let rows = self.rows.clone();
        let path = self.dir.join(format!("{key}.json"));
        Ok(tokio::spawn(async move {
            let result = remove(&row, &path).await;
            let mut rows = rows.lock().await;
            if result.is_ok() {
                rows.remove(&row.id);
            } else {
                rows.insert(row.id.clone(), row.clone());
            }
            result.map(|()| Json(json!({"id": row.id, "ok": true})).into_response())
        }))
    }

    async fn presign(&self, req: Request) -> Result<Response> {
        if !matches!(
            read_json::<Region>(req, true).await?.region.as_str(),
            "" | "local"
        ) {
            return Err(err(
                400,
                "invalid_region",
                "Only the local region is available",
            ));
        }
        let mut uploads = self.uploads.lock().await;
        if uploads.len() >= MAX_PRESIGNED {
            return Err(err(429, "rate_limited", "Too many pending uploads"));
        }
        let (key, signature) = (id(), id());
        let url = format!("{}/upload/{key}?signature={signature}", self.config.origin);
        let (cancel, mut done) = watch::channel(());
        uploads.insert(
            key.clone(),
            Upload {
                signature,
                data: None,
                cancel,
            },
        );
        let expiry = Arc::downgrade(&self.uploads);
        let response = Json(json!({"upload_url":url, "context_s3_key":key})).into_response();
        tokio::spawn(async move {
            tokio::select! {
                _ = done.changed() => {},
                _ = sleep(MAX_AGE) => {
                    if let Some(uploads) = expiry.upgrade() {
                        uploads.lock().await.remove(&key);
                    }
                }
            }
        });
        Ok(response)
    }

    async fn upload(&self, req: Request, key: &str, signature: &str) -> Result<Response> {
        let invalid = || {
            err(
                403,
                "invalid_upload",
                "Missing, expired or consumed upload signature",
            )
        };
        let mut cancelled = {
            let mut uploads = self.uploads.lock().await;
            // Starting an upload consumes its signature. Its file counts until a build takes it.
            let started = uploads.values().filter(|u| u.signature.is_empty()).count();
            let upload = uploads.get_mut(key).ok_or_else(invalid)?;
            if upload.signature.is_empty() || !equal(&upload.signature, signature) {
                return Err(invalid());
            }
            if started >= MAX_STARTED {
                return Err(err(429, "rate_limited", "Too many pending uploads"));
            }
            upload.signature.clear();
            upload.cancel.subscribe()
        };
        let data = tokio::select! {
            _ = cancelled.changed() => return Err(invalid()),
            result = timeout(DEADLINE, receive(req, &self.dir)) => result
                .unwrap_or_else(|_| Err(err(400, "upload_error", "Upload deadline exceeded"))),
        };
        let mut uploads = self.uploads.lock().await;
        match data {
            Ok(data) => {
                uploads.get_mut(key).ok_or_else(invalid)?.data = Some(data);
                Ok(StatusCode::OK.into_response())
            }
            Err(error) => {
                uploads.remove(key);
                Err(error)
            }
        }
    }

    pub async fn start_build(
        &self,
        req: Request,
        reservation: Option<Reservation>,
    ) -> Result<Response> {
        static FILE: LazyLock<Regex> =
            LazyLock::new(|| Regex::new("^[A-Za-z0-9_.][A-Za-z0-9_.-]{0,254}$").unwrap());
        let mut body: Build = read_json(req, false).await?;
        if body.default_cpu > 8 || body.default_ram_mb > 16384 {
            return Err(err(
                400,
                "invalid_resources",
                "Unsupported template resources",
            ));
        }
        if !matches!(body.region.as_str(), "" | "local") {
            return Err(err(
                400,
                "invalid_region",
                "Only the local region is available",
            ));
        }
        if body.dockerfile.is_empty() {
            body.dockerfile = "Dockerfile".into();
        }
        if !NAME.is_match(&body.name)
            || body.name == self.config.template
            || !FILE.is_match(&body.dockerfile)
            || matches!(body.dockerfile.as_str(), "." | "..")
            || body.entrypoint.len() > 4096
            || body.entrypoint.contains('\0')
        {
            return Err(err(
                400,
                "invalid_template",
                "Invalid template name, Dockerfile basename or entrypoint",
            ));
        }
        let permit = self
            .slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| err(429, "rate_limited", "Too many concurrent builds"))?;
        let file = {
            let mut uploads = self.uploads.lock().await;
            let file = uploads
                .get_mut(&body.context_s3_key)
                .and_then(|u| u.data.take())
                .ok_or_else(|| err(400, "invalid_context", "Upload a fresh build context first"))?;
            uploads.remove(&body.context_s3_key);
            file
        };
        let id = format!("tpl_{}", id());
        let row = Template {
            image: image_name(&id),
            id,
            name: body.name,
            state: "building".into(),
            created_at: Utc::now(),
            entrypoint: body.entrypoint,
            build_logs: String::new(),
            cpu: body.default_cpu,
            ram: body.default_ram_mb,
            disk: body.default_disk_gb,
            source_template_id: String::new(),
        };
        self.enqueue(
            row,
            Context::Full(file, body.dockerfile),
            (permit, reservation),
        )
        .await
    }

    async fn start_patch(&self, body: Patch) -> Result<Response> {
        let bad = || {
            err(
                400,
                "invalid_patch",
                "Use a new name, unique uploaded files and clean absolute guest paths",
            )
        };
        let mut paths = HashSet::new();
        let mut keys = HashSet::new();
        if !NAME.is_match(&body.name)
            || body.name == self.config.template
            || !(1..=4).contains(&body.files.len())
            || body.files.iter().any(|f| {
                !valid_patch_file(f) || !paths.insert(&f.guest_path) || !keys.insert(&f.s3_key)
            })
        {
            return Err(bad());
        }
        let source = self
            .resolve(&body.source_template_name)
            .await
            .filter(|t| t.id != self.config.template && t.image == image_name(&t.id))
            .ok_or_else(|| {
                err(
                    404,
                    "template_not_found",
                    "Use a ready Sandport build as the patch source",
                )
            })?;
        if !available(&source.image).await {
            return Err(err(
                409,
                "template_not_ready",
                "Source template image is unavailable on this host",
            ));
        }
        // The patch layer is added by the host's builder, which must never run a tenant's trigger.
        if self.config.builder.is_some() {
            let format = "{{range .Config.OnBuild}}x{{end}}";
            let triggers = docker(&["image", "inspect", "--format", format, &source.image]).await?;
            if !triggers.is_empty() {
                return Err(err(
                    409,
                    "template_not_ready",
                    "Rebuild the source template. It has ONBUILD instructions from an earlier version",
                ));
            }
        }
        let permit = self
            .slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| err(429, "rate_limited", "Too many concurrent builds"))?;
        let files = {
            let mut uploads = self.uploads.lock().await;
            if body
                .files
                .iter()
                .any(|f| uploads.get(&f.s3_key).is_none_or(|u| u.data.is_none()))
            {
                return Err(bad());
            }
            body.files
                .into_iter()
                .map(|f| {
                    let file = uploads
                        .remove(&f.s3_key)
                        .and_then(|u| u.data)
                        .ok_or_else(bad)?;
                    Ok((f, file))
                })
                .collect::<Result<Vec<_>>>()?
        };
        let id = format!("tpl_{}", id());
        let row = Template {
            image: image_name(&id),
            id,
            name: body.name,
            source_template_id: source.id,
            cpu: source.cpu,
            ram: source.ram,
            disk: source.disk,
            entrypoint: source.entrypoint,
            state: "building".into(),
            created_at: Utc::now(),
            ..Template::default()
        };
        self.enqueue(row, Context::Layer(source.image, files), (permit, None))
            .await
    }

    async fn enqueue(
        &self,
        mut row: Template,
        context: Context,
        slot: (tokio::sync::OwnedSemaphorePermit, Option<Reservation>),
    ) -> Result<Response> {
        let path = self.dir.join(format!("{}.json", row.id));
        let rows = self.rows.clone();
        let dir = self.dir.clone();
        let config = self.config.clone();
        let shutdown = self.shutdown.clone();
        let mut records = rows.lock().await;
        if !row.source_template_id.is_empty()
            && records
                .get(&row.source_template_id)
                .is_none_or(|source| source.state != "ready")
        {
            return Err(err(409, "template_not_found", "Source template removed"));
        }
        save_json(&path, &row)?;
        records.insert(row.id.clone(), row.clone());
        drop(records);
        let response = Json(&row).into_response();
        tokio::spawn(async move {
            let _slot = slot;
            let result = match context {
                Context::Full(file, name) if config.builder.is_some() => {
                    build_isolated(&config, &dir, &row, (file, name), &shutdown).await
                }
                context => timeout(DEADLINE, build(&dir, &row, context))
                    .await
                    .unwrap_or(Err("Docker build deadline exceeded"))
                    .map_err(String::from),
            };
            match result {
                Ok(()) => row.state = "ready".into(),
                Err(reason) => {
                    row.state = "failed".into();
                    row.build_logs = format!("[build failed] {reason}");
                }
            }
            if save_json(&path, &row).is_ok() {
                // Logs stay on disk, so failed builds do not fill memory.
                row.build_logs.clear();
            } else {
                row.state = "failed".into();
                row.build_logs = "[build failed] cannot persist template".into();
            }
            rows.lock().await.insert(row.id.clone(), row);
        });
        Ok(response)
    }
}

async fn remove(row: &Template, path: &Path) -> Result<()> {
    // An interrupted build can leave an image, and an interrupted delete can leave none.
    let removed = docker(&["image", "rm", "--no-prune", &row.image])
        .await
        .is_ok()
        || docker(&["image", "ls", "-q", &row.image])
            .await
            .is_ok_and(|ids| ids.is_empty());
    if !removed {
        return Err(err(502, "docker_error", "Cannot remove template image"));
    }
    fs::remove_file(path)?;
    Ok(())
}

async fn receive(req: Request, dir: &Path) -> Result<File> {
    let large = || err(413, "upload_too_large", "Maximum upload size is 1 GiB");
    if header(&req, "content-length")
        .parse::<u64>()
        .is_ok_and(|n| n > MAX_UPLOAD)
    {
        return Err(large());
    }
    let mut stream = req.into_body().into_data_stream();
    let mut file = tokio::fs::File::from_std(tempfile::tempfile_in(dir)?);
    let mut size = 0u64;
    while let Some(chunk) = stream.next().await {
        let chunk =
            chunk.map_err(|e| body_error(e, err(400, "upload_error", "Could not read upload")))?;
        size += chunk.len() as u64;
        if size > MAX_UPLOAD {
            return Err(large());
        }
        file.write_all(&chunk).await?;
    }
    file.flush().await?;
    let file = file.into_std().await;
    let mut magic = [0; 2];
    if file.read_exact_at(&mut magic, 0).is_err() || magic != [0x1f, 0x8b] {
        return Err(err(400, "invalid_context", "Expected a gzip upload"));
    }
    Ok(file)
}

fn valid_patch_file(file: &PatchFile) -> bool {
    let path = &file.guest_path;
    let mode = file.mode.unwrap_or(0o644);
    path.len() <= 4096
        && path.starts_with('/')
        && !path.starts_with("/.sandport")
        && path[1..].split('/').all(|part| {
            !matches!(part, "" | "." | "..")
                && part.len() <= 255
                && part
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"._+-".contains(&c))
        })
        && matches!(mode & !0o777, 0 | 0o100000)
}

fn layer(dir: &Path, image: String, files: Vec<(PatchFile, File)>) -> io::Result<(File, String)> {
    let mut archive = tar::Builder::new(tempfile::tempfile_in(dir)?);
    let mut instructions = format!("FROM {image}\n");
    let mut remaining = MAX_EXPANDED;
    for (i, (f, mut data)) in files.into_iter().enumerate() {
        data.rewind()?;
        let mut file = tempfile::tempfile_in(dir)?;
        let size = io::copy(
            &mut MultiGzDecoder::new(data).take(remaining + 1),
            &mut file,
        )?;
        remaining = remaining
            .checked_sub(size)
            .ok_or_else(|| io::Error::other("Patch too large"))?;
        file.rewind()?;
        let name = format!("file-{i}");
        let mut header = tar::Header::new_ustar();
        header.set_size(size);
        header.set_mode(0o600);
        archive.append_data(&mut header, &name, file)?;
        let mode = f.mode.unwrap_or(0o644) & 0o777;
        instructions.push_str(&format!(
            "COPY --chmod={mode:04o} {name} {}\n",
            f.guest_path
        ));
    }
    let mut header = tar::Header::new_ustar();
    header.set_mode(0o644);
    header.set_size(instructions.len() as u64);
    archive.append_data(&mut header, "Dockerfile", instructions.as_bytes())?;
    let mut tar = archive.into_inner()?;
    tar.rewind()?;
    Ok((tar, "Dockerfile".into()))
}

fn work_dir(dir: &Path) -> io::Result<tempfile::TempDir> {
    tempfile::Builder::new().prefix(WORK_PREFIX).tempdir_in(dir)
}

async fn build_isolated(
    c: &Config,
    dir: &Path,
    row: &Template,
    (file, dockerfile): (File, String),
    shutdown: &CancellationToken,
) -> std::result::Result<(), String> {
    const FAILED: &str =
        "Isolated build failed. Check the Dockerfile, its network access and --build-memory-mb.";
    let work = work_dir(dir).map_err(|_| "Cannot create isolated directory")?;
    let limit = c.builder.as_ref().ok_or(FAILED)?.bytes();
    let mut log = Vec::new();
    let mut started = false;
    let run = async {
        let (target, name) = (work.path().join("context.tgz"), dockerfile.clone());
        tokio::task::spawn_blocking(move || {
            let mut file = validate(file, &name, MAX_EXPANDED)?;
            io::copy(&mut file, &mut File::create(target)?)
        })
        .await
        .ok()
        .and_then(|r| r.ok())
        .ok_or("invalid or oversized gzip input, or missing Dockerfile")?;
        started = true;
        let output = crate::backend::builder::build(c, &row.id, &dockerfile, work.path(), &mut log)
            .await
            .map_err(|_| FAILED)?;
        let id = row.id.clone();
        let image =
            tokio::task::spawn_blocking(move || crate::image::Image::read(output, &id, limit))
                .await
                .ok()
                .and_then(|r| r.ok())
                .ok_or("The build returned an invalid or oversized image")?;
        crate::backend::builder::load(image, row.image.clone())
            .await
            .map_err(|_| "Docker could not load the built image")?;
        if available(&row.image).await {
            Ok(())
        } else {
            Err("Docker could not load the built image")
        }
    };
    let result = tokio::select! {
        result = timeout(DEADLINE, run) => {
            result.unwrap_or(Err("Isolated build deadline exceeded"))
        }
        _ = shutdown.cancelled() => Err("server stopped during build"),
    };
    // The caller holds the reservation until the guest is really gone.
    if started {
        crate::backend::builder::cleanup_until_gone(c, &row.id).await;
        if result.is_err() {
            // Docker can finish a create after its client is gone, and much later on a busy host.
            sleep(Duration::from_secs(1)).await;
            let _ = crate::backend::builder::cleanup(c, &row.id).await;
            let _ = docker(&["image", "rm", &row.image]).await;
            let (c, id) = (c.clone(), row.id.clone());
            tokio::spawn(async move {
                for delay in [10, 60, 600] {
                    sleep(Duration::from_secs(delay)).await;
                    let _ = crate::backend::builder::cleanup(&c, &id).await;
                }
            });
        }
    }
    result.map_err(|reason| {
        let log = crate::backend::builder::log_text(&log);
        format!("{reason}\n\n{log}").trim_end().to_owned()
    })
}

async fn build(
    dir: &Path,
    row: &Template,
    input: Context,
) -> std::result::Result<(), &'static str> {
    let temp = dir.to_owned();
    let (context, name) = tokio::task::spawn_blocking(move || match input {
        Context::Full(file, dockerfile) => {
            validate(file, &dockerfile, MAX_EXPANDED).map(|file| (file, dockerfile))
        }
        Context::Layer(image, files) => layer(&temp, image, files),
    })
    .await
    .ok()
    .and_then(|f| f.ok())
    .ok_or("invalid or oversized gzip input, or missing Dockerfile")?;
    let cwd = work_dir(dir).map_err(|_| "Cannot create isolated directory")?;
    // Keep Docker's relative file lookups isolated and avoid logging credentials from RUN.
    let mut engine = crate::backend::engine_command();
    engine.arg("build");
    if crate::backend::engine() == "docker" {
        engine.arg("--load");
    }
    let status = engine
        .args([
            "--tag",
            &row.image,
            "--label",
            &format!("sandport.template={}", row.id),
            "--file",
            &name,
            "-",
        ])
        .current_dir(cwd.path())
        .stdin(context)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .status()
        .await;
    if status.is_ok_and(|s| s.success()) {
        Ok(())
    } else {
        Err("Docker build failed. Check the Dockerfile and Docker daemon.")
    }
}

fn validate(mut file: File, dockerfile: &str, limit: u64) -> io::Result<File> {
    let invalid = || io::Error::other("Invalid template context");
    file.rewind()?;
    let mut data = MultiGzDecoder::new(&file).take(limit + 1);
    let mut found = false;
    let mut extended: Option<PathBuf> = None;
    // Inspect raw metadata entries to cap their allocations before the tar crate reads them.
    for entry in tar::Archive::new(&mut data).entries()?.raw(true) {
        let mut entry = entry?;
        let kind = entry.header().entry_type();
        if entry.size() > limit || kind.is_gnu_sparse() {
            return Err(invalid());
        }
        if kind.is_gnu_longname()
            || kind.is_gnu_longlink()
            || kind.is_pax_local_extensions()
            || kind.is_pax_global_extensions()
        {
            if entry.size() > 1 << 20 {
                return Err(invalid());
            }
            if kind.is_gnu_longname() {
                let mut name = Vec::new();
                entry.read_to_end(&mut name)?;
                let bytes = name.strip_suffix(&[0]).unwrap_or(&name);
                extended = Some(std::ffi::OsStr::from_bytes(bytes).into());
            } else if let Some(fields) = entry.pax_extensions()? {
                for field in fields {
                    let field = field?;
                    match field.key_bytes() {
                        b"path" if kind.is_pax_local_extensions() => {
                            extended =
                                Some(std::ffi::OsStr::from_bytes(field.value_bytes()).into());
                        }
                        b"path" | b"size" => return Err(invalid()),
                        _ => {}
                    }
                }
            }
            continue;
        }
        let path = extended.take().unwrap_or(entry.path()?.into_owned());
        if path.is_absolute() || path.components().any(|c| c == Component::ParentDir) {
            return Err(invalid());
        }
        if path.strip_prefix(".").unwrap_or(&path) == Path::new(dockerfile) {
            found = kind.is_file();
        }
    }
    io::copy(&mut data, &mut io::sink())?;
    if data.limit() == 0 || !found || extended.is_some() {
        return Err(invalid());
    }
    file.rewind()?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::{Body, to_bytes};
    use flate2::{Compression, write::GzEncoder};

    fn archive(extra_path: Option<&str>) -> File {
        let out = GzEncoder::new(tempfile::tempfile().unwrap(), Compression::fast());
        let mut tar = tar::Builder::new(out);
        let mut header = tar::Header::new_ustar();
        let body = b"FROM scratch\n";
        header.set_size(body.len() as u64);
        tar.append_data(&mut header, "Dockerfile", body.as_slice())
            .unwrap();
        if let Some(path) = extra_path {
            tar.append_pax_extensions([("path", path.as_bytes())])
                .unwrap();
            tar.append_data(&mut header, "extra", body.as_slice())
                .unwrap();
        }
        tar.into_inner().unwrap().finish().unwrap()
    }

    #[test]
    fn contexts_are_bounded_and_do_not_escape() {
        let mut file = validate(archive(Some("dir/note")), "Dockerfile", 4096).unwrap();
        assert_eq!(file.stream_position().unwrap(), 0);
        assert!(validate(archive(None), "Dockerfile", 1800).is_err());
        assert!(validate(archive(None), "Other", MAX_EXPANDED).is_err());
        for invalid in ["/absolute", "sub/../../escape"] {
            assert!(validate(archive(Some(invalid)), "Dockerfile", MAX_EXPANDED).is_err());
        }
    }

    #[tokio::test]
    async fn idle_presigns_do_not_block_uploads() {
        let root = tempfile::tempdir().unwrap();
        let config = Config::test(root.path().to_owned());
        let store = Templates::new(&config).await.unwrap();
        let presign = async || {
            let req = Request::post("/v1/templates/from-build/presign")
                .body(Body::empty())
                .unwrap();
            let res = store.handle(req).await?;
            let bytes = to_bytes(res.into_body(), 4096).await.unwrap();
            let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            Ok::<_, crate::ApiError>(body["upload_url"].as_str().unwrap().to_owned())
        };
        let put = async |url: &str| {
            let body = Body::from(vec![0x1f, 0x8b]);
            store.handle(Request::put(url).body(body).unwrap()).await
        };
        let mut urls = Vec::new();
        for _ in 0..5 {
            urls.push(presign().await.unwrap());
        }
        for url in &urls[..4] {
            assert!(put(url).await.is_ok());
        }
        assert_eq!(put(&urls[4]).await.unwrap_err().status, 429);
        store
            .uploads
            .lock()
            .await
            .retain(|key, _| !urls[0].contains(key));
        assert!(
            put(&urls[4]).await.is_ok(),
            "a refused upload can be retried"
        );
        while store.uploads.lock().await.len() < MAX_PRESIGNED {
            presign().await.unwrap();
        }
        assert_eq!(presign().await.unwrap_err().status, 429);
    }

    #[tokio::test]
    async fn signed_upload_is_single_use_and_bad_patch_does_not_consume_it() {
        let root = tempfile::tempdir().unwrap();
        let config = Config::test(root.path().to_owned());
        let store = Templates::new(&config).await.unwrap();
        let post = |path: &str, data: String| Request::post(path).body(Body::from(data)).unwrap();
        let req = post("/v1/templates/from-build/presign", "{}".into());
        let res = store.handle(req).await.unwrap();
        let bytes = to_bytes(res.into_body(), 4096).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let url = body["upload_url"].as_str().unwrap();
        let put = |uri: &str| {
            Request::put(uri)
                .body(Body::from(vec![0x1f, 0x8b]))
                .unwrap()
        };
        assert!(
            store
                .handle(put(url.split('?').next().unwrap()))
                .await
                .is_err()
        );
        assert!(store.handle(put(url)).await.is_ok());
        assert!(store.handle(put(url)).await.is_err());
        assert_eq!(fs::read_dir(&store.dir).unwrap().count(), 0);
        let patch = json!({"files":[{"s3_key":body["context_s3_key"]}]});
        assert!(
            store
                .handle(post("/v1/templates/from-patch", patch.to_string()))
                .await
                .is_err()
        );
        assert_eq!(store.uploads.lock().await.len(), 1);
    }
}
