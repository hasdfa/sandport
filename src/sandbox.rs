use crate::{
    App, Config, Result, docker, err, guest, header, id,
    preview::{self, Exposure},
    query, read_json, save_json, unsupported,
    volumes::MountRequest,
};
use axum::{
    Json,
    extract::Request,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Utc};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap},
    fs,
    path::PathBuf,
    sync::LazyLock,
};
use tokio_util::sync::CancellationToken;

#[derive(Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Create {
    name: String,
    template: String,
    #[serde(rename = "type")]
    kind: String,
    cpu: u32,
    ram_mb: u32,
    disk_gb: u32,
    region: String,
    auto_stop_minutes: Option<u32>,
    auto_resume: Option<bool>,
    ttl_seconds: u32,
    allow_internet_access: Option<bool>,
    env: BTreeMap<String, String>,
    #[serde(rename = "envVars")]
    env_vars: BTreeMap<String, String>,
    metadata: BTreeMap<String, Value>,
    expose: Vec<Exposure>,
    volumes: BTreeMap<String, MountRequest>,
    backup_interval_min: u32,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Patch {
    name: Option<String>,
    auto_stop_minutes: Option<u32>,
    auto_resume: Option<bool>,
    ttl_seconds: Option<u32>,
}

fn valid_name(name: &str) -> bool {
    static NAME: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$").unwrap());
    name.is_empty() || NAME.is_match(name)
}
fn ttl(seconds: u32) -> bool {
    (60..=86400).contains(&seconds)
}
fn now() -> i64 {
    Utc::now().timestamp_millis()
}
fn date(t: i64) -> String {
    DateTime::from_timestamp_millis(t)
        .unwrap_or_default()
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

#[derive(Serialize, Deserialize, Default)]
pub struct Sandbox {
    pub id: String,
    pub backend: String,
    name: String,
    pub template: String,
    kind: String,
    pub state: String,
    key: String,
    hash: String,
    pub cpu: u32,
    pub ram: u32,
    disk: u32,
    auto_stop: u32,
    pub resume: bool,
    pub paused: bool,
    created: i64,
    started: i64,
    last: i64,
    expires: i64,
    pub env: BTreeMap<String, String>,
    metadata: BTreeMap<String, Value>,
    pub ports: BTreeMap<u16, String>,
    pub revoked: BTreeMap<String, i64>,
    mounts: Vec<Value>,
    failures: Vec<Value>,
    pub ip: String,
    #[serde(skip)]
    token: CancellationToken,
}
type Boxes = HashMap<String, Sandbox>;

pub fn busy(boxes: &Boxes, name: &str, shared: bool) -> bool {
    boxes.values().any(|b| {
        b.mounts
            .iter()
            .any(|m| m["volume_name"] == name && (!shared || m["share"] != "node"))
    })
}

fn unique(boxes: &Boxes, name: &str, except: &str) -> Result<()> {
    if !name.is_empty() && boxes.values().any(|b| b.id != except && b.name == name) {
        return Err(err(409, "name_taken", "Sandbox name in use"));
    }
    Ok(())
}

pub async fn load(c: &Config) -> Result<Boxes> {
    let dir = c.dir.join("boxes");
    fs::create_dir_all(&dir)?;
    let mut boxes = Boxes::new();
    let pattern = Regex::new(r"^sbx_[a-f0-9]{32}$").unwrap();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let mut b: Sandbox =
            serde_json::from_slice(&fs::read(entry.path().join("rust-state.json"))?)?;
        if !pattern.is_match(&b.id) || entry.file_name() != b.id.as_str() || b.backend != c.backend
        {
            return Err(err(
                500,
                "storage_error",
                "Invalid sandbox or incorrect backend",
            ));
        }
        if matches!(b.state.as_str(), "deleting" | "provisioning") {
            b.remove(c).await?;
            continue;
        }
        if b.backend == "docker" {
            b.inspect().await?;
        }
        boxes.insert(b.id.clone(), b);
    }
    Ok(boxes)
}

impl Sandbox {
    pub fn path(&self, c: &Config) -> PathBuf {
        c.dir.join("boxes").join(&self.id)
    }
    fn save(&self, c: &Config) -> Result<()> {
        save_json(&self.path(c).join("rust-state.json"), self)
    }
    fn view(&self, c: &Config) -> Value {
        let mut metadata = self.metadata.clone();
        let exposures: BTreeMap<_, _> = self
            .ports
            .keys()
            .map(|p| (*p, json!({"public":false})))
            .collect();
        metadata.insert("exposures".into(), json!(exposures));
        let created = date(self.created);
        let mut v = json!({"id":self.id,"name":self.name,"state":self.state,"templateId":self.template,
            "type":self.kind,"runtime":self.backend,"via":self.backend,"api_url":c.origin,"region":"local",
            "metadata":metadata,"exposedPorts":self.ports.keys().collect::<Vec<_>>(),
            "createdAt":created,"created_at":created,"autoResume":self.resume,
            "auto_stop_minutes":self.auto_stop,"memory_saved":self.paused,
            "cpu":self.cpu,"ramMb":self.ram,"diskGb":self.disk,"agent_ready":self.state=="running",
            "volume_mounts":self.mounts,"volume_mount_failures":self.failures});
        if self.started != 0 {
            v["startedAt"] = date(self.started).into();
        }
        if self.expires != 0 {
            v["expires_at"] = date(self.expires).into();
        }
        v
    }

    fn running(&mut self) {
        self.token.cancel();
        self.token = CancellationToken::new();
        self.state = "running".into();
        self.started = now();
        self.last = self.started;
    }
    async fn start(&mut self) -> Result<()> {
        match self.state.as_str() {
            "running" => return Ok(()),
            "stopped" | "archived" => {}
            _ => return Err(err(503, "unavailable", "Cannot start sandbox")),
        }
        if self.backend == "docker" {
            self.start_container().await?;
        }
        self.running();
        Ok(())
    }
    async fn stop(&mut self) -> Result<()> {
        if self.paused {
            self.start().await?;
        }
        if self.state == "running" {
            if self.backend == "docker" {
                docker(&["stop", "-t", "5", &self.container()]).await?;
            }
            self.stopped(false);
        }
        Ok(())
    }
    fn stopped(&mut self, paused: bool) {
        self.token.cancel();
        self.paused = paused;
        self.state = "stopped".into();
        self.ip.clear();
    }
    fn ready(&self) -> Result<()> {
        if self.state != "running" {
            return Err(err(409, "sandbox_not_running", "Sandbox not running"));
        }
        Ok(())
    }
    pub async fn access(&mut self, c: &Config, resume: bool) -> Result<()> {
        if resume && self.state != "running" {
            self.start().await?;
            self.save(c)?;
        }
        self.ready()?;
        self.last = now();
        Ok(())
    }
    async fn remove(&mut self, c: &Config) -> Result<()> {
        self.token.cancel();
        self.state = "deleting".into();
        self.save(c)?;
        self.cleanup().await?;
        fs::remove_dir_all(self.path(c))?;
        Ok(())
    }
}

impl App {
    pub async fn sweep(&self) {
        let t = now();
        let mut boxes = self.boxes.lock().await;
        let mut removed = Vec::new();
        for b in boxes.values_mut() {
            if b.state == "deleting"
                || b.state == "provisioning"
                || (b.expires != 0 && t >= b.expires)
            {
                if b.remove(&self.config).await.is_ok() {
                    removed.push(b.id.clone());
                }
            } else if b.state == "running"
                && b.auto_stop > 0
                && t - b.last >= i64::from(b.auto_stop) * 60_000
                && b.stop().await.is_ok()
            {
                let _ = b.save(&self.config);
            }
        }
        for sid in removed {
            boxes.remove(&sid);
        }
    }

    async fn create(&self, req: Request) -> Result<Response> {
        static VAR: LazyLock<Regex> =
            LazyLock::new(|| Regex::new("^[A-Za-z_][A-Za-z_0-9]*$").unwrap());
        let c = &self.config;
        let local = c.backend == "local";
        let key = header(&req, "idempotency-key").to_owned();
        let mut input: Create = read_json(req, false).await?;
        if (!key.is_empty() && !(8..=255).contains(&key.len()))
            || !valid_name(&input.name)
            || !matches!(input.kind.as_str(), "" | "ephemeral" | "persistent")
            || (input.ttl_seconds != 0 && !ttl(input.ttl_seconds))
            || input.auto_stop_minutes.is_some_and(|n| n > 43200)
            || input.cpu > 8
            || input.ram_mb > 16384
            || !matches!(input.region.as_str(), "" | "local")
            || input.backup_interval_min != 0
            || (!c.internet && input.allow_internet_access == Some(true))
            || input.expose.iter().any(|e| !e.valid())
        {
            return Err(err(
                400,
                "invalid_request",
                "Invalid or unsupported sandbox settings",
            ));
        }
        if input.template.is_empty() {
            input.template = c.template.clone();
        }
        if input.kind.is_empty() {
            input.kind = "ephemeral".into();
        }
        if local
            && (input.template != c.template
                || !input.volumes.is_empty()
                || !input.expose.is_empty()
                || input.cpu != 0
                || input.ram_mb != 0
                || input.disk_gb != 0)
        {
            return Err(unsupported());
        }
        let hash = hex::encode(Sha256::digest(serde_json::to_vec(&input)?));
        let mut env = input.env;
        env.extend(input.env_vars);
        if env.iter().any(|(k, v)| {
            !VAR.is_match(k) || v.contains('\0') || (!local && v.contains(['\n', '\r']))
        }) {
            return Err(err(400, "invalid_env", "Invalid environment"));
        }
        if serde_json::to_vec(&env)?.len() > 96 << 10 {
            return Err(err(413, "invalid_env", "Environment too large"));
        }
        let mut boxes = self.boxes.lock().await;
        if !key.is_empty()
            && let Some(old) = boxes.values().find(|b| b.key == key)
        {
            if old.hash != hash {
                return Err(err(
                    409,
                    "idempotency_conflict",
                    "Same key used with a different request",
                ));
            }
            let mut view = old.view(c);
            view["replayed"] = true.into();
            return Ok(Json(view).into_response());
        }
        unique(&boxes, &input.name, "")?;
        if boxes.len() >= 64 {
            return Err(err(409, "capacity", "Sandbox limit reached"));
        }
        let tpl = if input.template == c.template {
            None
        } else {
            Some(
                self.templates
                    .resolve(&input.template)
                    .await
                    .ok_or_else(|| {
                        err(
                            404,
                            "template_not_found",
                            "No ready template with this ID or name",
                        )
                    })?,
            )
        };
        for m in input.volumes.values() {
            if busy(&boxes, &m.volume, m.share == "node") {
                return Err(err(409, "volume_busy", "Volume already mounted"));
            }
        }
        let mut mounts = self.volumes.mounts(&input.volumes)?;
        let sid = format!("sbx_{}", id());
        for v in &mut mounts.mounts {
            v["sandbox_id"] = sid.clone().into();
        }
        let created = now();
        let resource = |requested: u32, default: u32, fallback: u32| {
            if requested != 0 {
                requested
            } else if default != 0 {
                default
            } else if local {
                0
            } else {
                fallback
            }
        };
        let t = tpl.as_ref();
        let sandbox = Sandbox {
            id: sid.clone(),
            backend: c.backend.clone(),
            name: input.name,
            template: t.map_or_else(|| c.template.clone(), |t| t.id.clone()),
            state: "provisioning".into(),
            key,
            hash,
            cpu: resource(input.cpu, t.map_or(0, |t| t.cpu), 2),
            ram: resource(input.ram_mb, t.map_or(0, |t| t.ram), 4096),
            disk: resource(input.disk_gb, t.map_or(0, |t| t.disk), 0),
            auto_stop: input
                .auto_stop_minutes
                .unwrap_or(if input.kind == "persistent" { 0 } else { 60 }),
            kind: input.kind,
            resume: input.auto_resume.unwrap_or(true),
            created,
            expires: if input.ttl_seconds == 0 {
                0
            } else {
                created + i64::from(input.ttl_seconds) * 1000
            },
            env: if local { env.clone() } else { BTreeMap::new() },
            metadata: input.metadata,
            mounts: mounts.mounts,
            failures: mounts.failures,
            ..Default::default()
        };
        fs::create_dir_all(sandbox.path(c).join("workspace"))?;
        if let Err(e) = sandbox.save(c) {
            let _ = fs::remove_dir_all(sandbox.path(c));
            return Err(e);
        }
        let b = boxes.entry(sid.clone()).or_insert(sandbox);
        let image = t.map_or(c.image.as_str(), |t| t.image.as_str());
        let entry = t.map_or("", |t| t.entrypoint.as_str());
        let internet = c.internet && input.allow_internet_access.unwrap_or(true);
        if b.boot(c, image, entry, &env, &mounts.args, internet)
            .await
            .is_err()
        {
            if b.remove(c).await.is_ok() {
                boxes.remove(&sid);
            }
            return Err(err(
                503,
                "provision_failed",
                "Check the image or namespace permissions",
            ));
        }
        b.running();
        let exposed: Vec<_> = input
            .expose
            .iter()
            .map(|p| preview::expose(c, b, p))
            .collect();
        if let Err(e) = b.save(c) {
            if b.remove(c).await.is_ok() {
                boxes.remove(&sid);
            }
            return Err(e);
        }
        let mut response = b.view(c);
        response["exposed"] = Value::Array(exposed);
        Ok((StatusCode::CREATED, Json(response)).into_response())
    }

    async fn list(&self, req: Request) -> Result<Response> {
        let q = query(&req);
        let invalid = || err(400, "invalid_pagination", "Invalid page");
        let number = |k: &str, d: usize| {
            q.get(k)
                .map_or(Ok(d), |s| s.parse::<usize>().map_err(|_| invalid()))
        };
        let (limit, offset) = (number("limit", 50)?, number("offset", 0)?);
        if !(1..=200).contains(&limit) {
            return Err(invalid());
        }
        let keep = |k: &str, v: &str| q.get(k).is_none_or(|s| s.is_empty() || s == v);
        let boxes = self.boxes.lock().await;
        let mut all: Vec<_> = boxes
            .values()
            .filter(|b| {
                keep("state", &b.state) && keep("runtime", &b.backend) && keep("name", &b.name)
            })
            .collect();
        all.sort_by_key(|b| (std::cmp::Reverse(b.created), &b.id));
        let total = all.len();
        let rows: Vec<_> = all
            .into_iter()
            .skip(offset)
            .take(limit)
            .map(|b| b.view(&self.config))
            .collect();
        drop(boxes);
        if q.get("paginated").is_some_and(|s| s == "true") {
            Ok(Json(json!({"rows":rows,"limit":limit,"offset":offset,"total":total,"has_more":offset.saturating_add(limit)<total})).into_response())
        } else {
            Ok(Json(rows).into_response())
        }
    }

    pub async fn sandboxes(&self, req: Request, parts: &[&str]) -> Result<Response> {
        let c = &self.config;
        let method = req.method().clone();
        let method = method.as_str();
        let Some((&sid, rest)) = parts.split_first() else {
            return match method {
                "POST" => self.create(req).await,
                "GET" => self.list(req).await,
                _ => Err(unsupported()),
            };
        };
        let missing = || err(404, "sandbox_not_found", "No such sandbox");
        if matches!(rest.first(), Some(&"exec") | Some(&"files")) {
            let resume = rest == ["exec"] && query(&req).get("resume").is_some_and(|s| s == "true");
            let op = guest::operation(req, &rest.join("/")).await?;
            let (cmd, token) = {
                let mut boxes = self.boxes.lock().await;
                let b = boxes.get_mut(sid).ok_or_else(missing)?;
                b.access(c, resume).await?;
                (b.command(c)?, b.token.clone())
            };
            return guest::run(cmd, token, op).await;
        }
        let body: Value =
            if method == "PATCH" || (method == "POST" && rest.first() == Some(&"expose")) {
                read_json(req, false).await?
            } else {
                Value::Null
            };
        let mut boxes = self.boxes.lock().await;
        if let Some(name) = body.get("name").and_then(Value::as_str) {
            unique(&boxes, name, sid)?;
        }
        let b = boxes.get_mut(sid).ok_or_else(missing)?;
        let mut answer = None;
        match (method, rest) {
            ("GET", [] | ["volumes"]) => {
                if b.backend == "docker" && b.state != "deleting" {
                    b.inspect().await?;
                }
                return Ok(Json(if rest.is_empty() {
                    b.view(c)
                } else {
                    json!({"mounts":b.mounts})
                })
                .into_response());
            }
            ("DELETE", []) => {
                b.remove(c).await?;
                boxes.remove(sid);
                return Ok(Json(json!({"id":sid,"state":"deleted"})).into_response());
            }
            ("PATCH", []) => {
                let patch: Patch = serde_json::from_value(body.clone())?;
                if patch.ttl_seconds.is_some_and(|v| !ttl(v))
                    || patch.auto_stop_minutes.is_some_and(|n| n > 43200)
                    || patch.name.as_ref().is_some_and(|s| !valid_name(s))
                {
                    return Err(err(400, "invalid_request", "Invalid sandbox update"));
                }
                if body.get("name").is_some() {
                    b.name = patch.name.unwrap_or_default();
                }
                b.resume = patch.auto_resume.unwrap_or(b.resume);
                b.auto_stop = patch.auto_stop_minutes.unwrap_or(b.auto_stop);
                if let Some(seconds) = patch.ttl_seconds {
                    b.expires = now() + i64::from(seconds) * 1000;
                }
            }
            ("POST", ["stop" | "archive"]) => {
                b.stop().await?;
                if rest == ["archive"] && b.state == "stopped" {
                    b.state = "archived".into();
                }
            }
            ("POST", ["start" | "resume"]) => {
                let paused = b.paused;
                let restore = if b.state == "running" {
                    "running"
                } else if paused {
                    "memory"
                } else {
                    "disk_only"
                };
                b.start().await?;
                let mut v = b.view(c);
                v["restore"] = restore.into();
                v["ram_restored"] = paused.into();
                answer = Some(v);
            }
            ("POST", ["restart"]) => {
                b.stop().await?;
                b.start().await?;
            }
            ("POST", ["pause"]) if b.backend == "docker" => {
                if !b.paused {
                    b.ready()?;
                    docker(&["pause", &b.container()]).await?;
                    b.stopped(true);
                }
            }
            ("POST", ["expose"]) if b.backend == "docker" => {
                let p: Exposure = serde_json::from_value(body)?;
                if !p.valid() {
                    return Err(unsupported());
                }
                b.ready()?;
                answer = Some(preview::expose(c, b, &p));
            }
            ("POST", ["expose", "revoke"]) => {
                preview::revoke(c, b, body["token"].as_str().unwrap_or_default())?;
                answer = Some(json!({"ok":true}));
            }
            ("DELETE", ["expose", p]) => {
                if p.parse::<u16>()
                    .ok()
                    .and_then(|port| b.ports.remove(&port))
                    .is_none()
                {
                    return Err(err(404, "not_exposed", "No such port"));
                }
                answer = Some(json!({"ok":true}));
            }
            _ => return Err(unsupported()),
        }
        b.save(c)?;
        Ok(Json(answer.unwrap_or_else(|| b.view(c))).into_response())
    }
}
