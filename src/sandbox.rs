mod events;
mod metrics;
mod pool;
mod telemetry;

use crate::{
    App, Config, Result, err, guest, header, id, mounts,
    preview::{self, Exposure},
    query, read_json, unsupported,
    volumes::{MountRequest, Volumes},
};
use axum::{
    Json,
    extract::Request,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Utc};
use futures_util::{StreamExt, stream};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs,
    path::PathBuf,
    sync::{
        Arc, LazyLock, Weak,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::sync::{Mutex, OwnedMutexGuard};
use tokio_util::sync::CancellationToken;

// How long the engine may still finish a create whose reply was lost.
const LATE_CREATE_MS: i64 = 120_000;
// Each lost create costs the engine two lookups per sweep. Past this number, forget the oldest.
const MAX_LOST: usize = 64;
// The CLI reads each line of its environment file, with the line break, into a buffer of this size.
const ENV_LINE: usize = 64 << 10;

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
fn missing() -> crate::ApiError {
    err(404, "sandbox_not_found", "No such sandbox")
}
fn ttl(seconds: u32) -> bool {
    (60..=86400).contains(&seconds)
}
fn valid_variable(name: &str, value: &str, local: bool) -> bool {
    static VAR: LazyLock<Regex> = LazyLock::new(|| Regex::new("^[A-Za-z_][A-Za-z_0-9]*$").unwrap());
    VAR.is_match(name) && !value.contains('\0') && (local || !value.contains(['\n', '\r']))
}
pub(crate) fn now() -> i64 {
    Utc::now().timestamp_millis()
}
fn date(t: i64) -> String {
    DateTime::from_timestamp_millis(t)
        .unwrap_or_default()
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

#[derive(Clone, Serialize, Deserialize, Default)]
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
    pub(crate) disk: u32,
    auto_stop: u32,
    pub resume: bool,
    pub paused: bool,
    created: i64,
    started: i64,
    last: i64,
    expires: i64,
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    env_keys: Option<BTreeSet<String>>,
    #[serde(default)]
    pub(crate) env_delta: BTreeMap<String, Option<String>>,
    metadata: BTreeMap<String, Value>,
    pub ports: BTreeMap<u16, String>,
    pub revoked: BTreeMap<String, i64>,
    pub(crate) mounts: Vec<Value>,
    #[serde(default)]
    pub(crate) live_mounts: bool,
    failures: Vec<Value>,
    pub ip: String,
    #[serde(skip)]
    pub(crate) generation: String,
    #[serde(skip)]
    pub(crate) inspected: Option<(std::time::Instant, u64)>,
    #[serde(skip)]
    metrics: Arc<metrics::Metrics>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) standby: bool,
    // When the outcome of a create last became unknown. Zero once the engine has answered.
    #[serde(default)]
    pub(crate) creating: i64,
    #[serde(skip)]
    pub(crate) token: CancellationToken,
    #[serde(skip)]
    pub(crate) processes: crate::processes::Processes,
    #[serde(skip)]
    pub(crate) guest: guest::Sessions,
    #[serde(skip)]
    helpers: guest::Helpers,
    #[serde(skip)]
    pub(crate) previews: preview::Streams,
    #[serde(skip)]
    gate: Arc<Mutex<()>>,
}
type Boxes = HashMap<String, Sandbox>;

pub(crate) const PLAN_ATTEMPTS: usize = 3;

// Volumes that are being restored or deleted, and the unfinished mount plans that a new claim outdates.
#[derive(Default)]
pub(crate) struct Claims {
    active: Vec<String>,
    plans: Vec<Weak<Plan>>,
}

#[derive(Default)]
pub(crate) struct Plan {
    volumes: Vec<String>,
    stale: AtomicBool,
}

impl Plan {
    pub(crate) fn stale(&self) -> bool {
        self.stale.load(Ordering::Relaxed)
    }
}

pub(crate) fn volume_claimed() -> crate::ApiError {
    err(409, "volume_busy", "Volume is being restored or deleted")
}

// Keeps new mounts away from a volume that is being restored or deleted.
pub(crate) struct Claim(Arc<App>, String);

impl Drop for Claim {
    fn drop(&mut self) {
        let active = &mut self.0.claims.lock().unwrap().active;
        if let Some(i) = active.iter().position(|name| *name == self.1) {
            active.swap_remove(i);
        }
    }
}

// Records of lost creates stay out of every limit, or one tenant could use it up for all.
pub(crate) fn occupied(boxes: &Boxes) -> usize {
    boxes.values().filter(|b| !b.lost()).count()
}

fn busy(boxes: &Boxes, name: &str, shared: bool) -> bool {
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

pub async fn load(c: &Config, volumes: &Volumes, require_egress_filter: bool) -> Result<Boxes> {
    let saved = c.store.load().await?;
    if saved.iter().any(|b| b.live_mounts) && !c.live_mounts {
        return Err(err(
            500,
            "configuration",
            "Data directory requires --live-mounts",
        ));
    }
    let mut boxes = Boxes::new();
    let mut rows = stream::iter(saved)
        .map(|mut b| async move {
            // The engine may have been down too, so time spent stopped does not count.
            if b.creating != 0 {
                b.creating = now();
            }
            let cleanup = b.standby || matches!(b.state.as_str(), "deleting" | "provisioning");
            if cleanup {
                if matches!(b.cleanup_record(c).await, Ok(true)) {
                    return Ok(None);
                }
                b.state = "deleting".into();
            }
            if require_egress_filter {
                crate::backend::network::verify_existing(&b, c).await?;
            }
            if cleanup {
                return Ok(Some(b));
            }
            if b.backend != "local" {
                if b.live_mounts {
                    mounts::recover(c, volumes, &mut b).await?;
                }
                b.reconcile().await;
            } else if !b.path(c).join("workspace").is_dir() {
                b.state = "lost".into();
            }
            Ok::<_, crate::ApiError>(Some(b))
        })
        .buffer_unordered(4);
    while let Some(row) = rows.next().await {
        if let Some(b) = row? {
            boxes.insert(b.id.clone(), b);
        }
    }
    Ok(boxes)
}

impl Sandbox {
    pub(crate) fn set_generation(&mut self, generation: String) {
        if self.generation != generation {
            if !self.generation.is_empty() {
                self.token.cancel();
                self.guest = Default::default();
                self.processes = Default::default();
            }
            self.generation = generation;
            self.inspected = None;
            self.metrics = Default::default();
        }
    }

    pub fn path(&self, c: &Config) -> PathBuf {
        c.dir.join("boxes").join(&self.id)
    }
    async fn reconcile(&mut self) {
        if self.inspect().await.is_err() {
            eprintln!("{}", json!({"event":"reconcile_failed","id":self.id}));
            self.state = "unavailable".into();
            self.ip.clear();
        }
    }
    pub(crate) fn observed(&mut self, running: bool) {
        if running && self.state == "unavailable" && !self.token.is_cancelled() {
            self.state = "running".into();
        } else if running && (self.state != "running" || self.token.is_cancelled()) {
            self.running();
        } else if !running {
            self.metrics = Default::default();
            self.token.cancel();
            self.guest = Default::default();
        }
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
        self.metrics = Default::default();
        self.inspected = None;
        self.token.cancel();
        self.processes = Default::default();
        self.guest = Default::default();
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
        if self.backend != "local" {
            return self.start_container().await;
        }
        self.running();
        Ok(())
    }
    async fn stop(&mut self) -> Result<()> {
        if self.paused {
            self.start().await?;
        }
        if self.state == "running" {
            if self.backend != "local" {
                self.transition("stop").await?;
            }
            self.stopped(false);
        }
        Ok(())
    }
    fn stopped(&mut self, paused: bool) {
        self.metrics = Default::default();
        self.inspected = None;
        self.token.cancel();
        self.guest = Default::default();
        self.paused = paused;
        self.state = "stopped".into();
        self.ip.clear();
    }
    // Only the ID is left, in case the engine still finishes the create.
    fn lost(&self) -> bool {
        self.state == "deleting" && self.creating != 0 && self.ram == 0
    }
    fn ready(&self) -> Result<()> {
        if self.state != "running" {
            return Err(err(409, "sandbox_not_running", "Sandbox not running"));
        }
        Ok(())
    }
    // Returns false while a container could still appear. Only its ID stays reserved.
    async fn cleanup_record(&mut self, c: &Config) -> Result<bool> {
        let found = self.cleanup().await.inspect_err(|_| {
            if self.creating != 0 {
                self.creating = now();
            }
        })?;
        if self.live_mounts {
            mounts::cleanup(c, self)?;
        }
        let path = self.path(c);
        tokio::task::spawn_blocking(move || crate::volumes::remove_folder(&path))
            .await
            .map_err(std::io::Error::other)??;
        if self.creating != 0 && !found && now() - self.creating < LATE_CREATE_MS {
            self.key.clear();
            self.name.clear();
            self.mounts.clear();
            (self.cpu, self.ram) = (0, 0);
            return Ok(false);
        }
        c.store.delete(&self.id).await?;
        Ok(true)
    }
}

impl App {
    // Operations on one sandbox wait for its owner. List and unrelated requests use the last published value.
    pub(crate) async fn checkout(&self, sid: &str) -> Result<(OwnedMutexGuard<()>, Sandbox)> {
        let gate = self
            .boxes
            .lock()
            .await
            .get(sid)
            .filter(|b| !b.standby)
            .ok_or_else(missing)?
            .gate
            .clone();
        let lease = gate.lock_owned().await;
        let b = self
            .boxes
            .lock()
            .await
            .get(sid)
            .ok_or_else(missing)?
            .clone();
        Ok((lease, b))
    }

    pub(crate) async fn helpers(&self, sid: &str) -> Result<guest::Helpers> {
        let boxes = self.boxes.lock().await;
        Ok(boxes.get(sid).ok_or_else(missing)?.helpers.clone())
    }

    pub(crate) async fn publish(&self, b: &Sandbox) -> Result<()> {
        self.config.store.save(b).await?;
        self.boxes.lock().await.insert(b.id.clone(), b.clone());
        Ok(())
    }

    pub(crate) async fn access(&self, b: &mut Sandbox, resume: bool) -> Result<()> {
        if matches!(b.state.as_str(), "deleting" | "provisioning") {
            return b.ready();
        }
        if b.backend != "local" {
            self.refresh(b, true).await?;
        }
        if resume && b.state != "running" {
            b.start().await?;
        }
        b.ready()?;
        b.last = now();
        self.publish(b).await
    }

    // A full disk must not block the deletion that frees it. If the server then dies midway, the
    // sandbox returns with its old record and the client has to delete it again.
    async fn publish_deletion(&self, b: &Sandbox) {
        if self.config.store.save(b).await.is_err() {
            eprintln!("{}", json!({"event":"delete_not_recorded","id":b.id}));
        }
        self.boxes.lock().await.insert(b.id.clone(), b.clone());
    }

    async fn remove(&self, b: &mut Sandbox) -> Result<()> {
        b.state = "deleting".into();
        self.publish_deletion(b).await;
        b.token.cancel();
        let cleaned = b.cleanup_record(&self.config).await;
        if b.creating != 0 && !matches!(cleaned, Ok(true)) {
            self.publish_deletion(b).await;
        }
        if cleaned? {
            self.boxes.lock().await.remove(&b.id);
        } else {
            self.forget_oldest_lost().await;
        }
        if self.config.warm_pool > 0 {
            self.pool_changed.notify_one();
        }
        Ok(())
    }

    async fn forget_oldest_lost(&self) {
        let mut boxes = self.boxes.lock().await;
        let mut lost: Vec<_> = boxes.values().filter(|b| b.lost()).collect();
        if lost.len() <= MAX_LOST {
            return;
        }
        lost.sort_by_key(|b| b.creating);
        // Skip a record that someone is working on, as they would publish it again.
        let Some((id, _lease)) = lost
            .iter()
            .find_map(|b| Some((b.id.clone(), b.gate.clone().try_lock_owned().ok()?)))
        else {
            return;
        };
        boxes.remove(&id);
        drop(boxes);
        eprintln!("{}", json!({"event":"lost_create_forgotten","id":id}));
        let _ = self.config.store.delete(&id).await;
    }

    pub(crate) fn volume_free(&self, boxes: &Boxes, name: &str, shared: bool) -> Result<()> {
        if busy(boxes, name, shared) {
            return Err(err(409, "volume_busy", "Volume already mounted"));
        }
        if self.claims.lock().unwrap().active.iter().any(|v| v == name) {
            return Err(volume_claimed());
        }
        Ok(())
    }

    // Call this before planning. Check the plan again under admission.
    pub(crate) fn watch_volumes(&self, volumes: Vec<String>) -> Arc<Plan> {
        let plan = Arc::new(Plan {
            volumes,
            ..Default::default()
        });
        let plans = &mut self.claims.lock().unwrap().plans;
        plans.retain(|p| p.strong_count() > 0);
        plans.push(Arc::downgrade(&plan));
        plan
    }

    // Returns nothing when a sandbox uses the volume. Slow volume work must not hold admission.
    pub(crate) async fn claim_volume(self: &Arc<Self>, name: &str) -> Option<Claim> {
        let _admission = self.admission.lock().await;
        if busy(&*self.boxes.lock().await, name, false) {
            return None;
        }
        let mut claims = self.claims.lock().unwrap();
        for plan in claims.plans.iter().filter_map(Weak::upgrade) {
            if plan.volumes.iter().any(|v| v == name) {
                plan.stale.store(true, Ordering::Relaxed);
            }
        }
        claims.active.push(name.to_owned());
        Some(Claim(self.clone(), name.to_owned()))
    }

    async fn maintain(&self, sid: &str) -> Result<()> {
        let (_lease, mut b) = self.checkout(sid).await?;
        b.guest.expire_idle();
        let t = now();
        if matches!(b.state.as_str(), "deleting" | "provisioning")
            || (b.expires != 0 && t >= b.expires)
        {
            return self.remove(&mut b).await;
        }
        let prior = (
            b.state.clone(),
            b.ip.clone(),
            b.paused,
            b.last,
            b.generation.clone(),
        );
        if b.backend != "local" {
            b.reconcile().await;
        }
        b.last = b.last.max(b.processes.last_input());
        if b.state == "running" && b.auto_stop > 0 && t - b.last >= i64::from(b.auto_stop) * 60_000
        {
            b.stop().await?;
        }
        if prior
            != (
                b.state.clone(),
                b.ip.clone(),
                b.paused,
                b.last,
                b.generation.clone(),
            )
        {
            self.publish(&b).await?;
        }
        Ok(())
    }

    pub async fn sweep(&self) {
        let ids = self
            .boxes
            .lock()
            .await
            .values()
            .map(|b| (b.id.clone(), b.standby))
            .collect::<Vec<_>>();
        stream::iter(ids)
            .for_each_concurrent(4, |(sid, standby)| async move {
                let result = if standby {
                    self.maintain_spare(&sid).await
                } else {
                    self.maintain(&sid).await
                };
                if let Err(e) = result
                    && e.status != 404
                {
                    eprintln!(
                        "{}",
                        json!({"event":"maintenance_failed","id":sid,"code":e.code})
                    );
                }
            })
            .await;
    }

    async fn create(&self, req: Request) -> Result<Response> {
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
        if (!matches!(c.backend.as_str(), "docker" | "gvisor" | "kata") && !input.expose.is_empty())
            || (c.backend == "docker-remote" && !input.volumes.is_empty())
            || (c.backend == "podman"
                && input
                    .volumes
                    .values()
                    .any(|m| !matches!(m.subdir.as_str(), "" | "/")))
        {
            return Err(unsupported());
        }
        let internet = c.internet && input.allow_internet_access.unwrap_or(true);
        if internet
            && matches!(c.backend.as_str(), "gvisor" | "kata")
            && input.volumes.contains_key("/etc/resolv.conf")
        {
            return Err(err(
                400,
                "invalid_volume",
                "gVisor and Kata reserve /etc/resolv.conf when Internet access is enabled",
            ));
        }
        let hash = hex::encode(Sha256::digest(serde_json::to_vec(&input)?));
        let mut env = input.env;
        env.extend(input.env_vars);
        if env.iter().any(|(k, v)| !valid_variable(k, v, local)) {
            return Err(err(400, "invalid_env", "Invalid environment"));
        }
        if serde_json::to_vec(&env)?.len() > 96 << 10 {
            return Err(err(413, "invalid_env", "Environment too large"));
        }
        if !local
            && !crate::backend::http::direct()
            && env.iter().any(|(k, v)| k.len() + v.len() + 2 > ENV_LINE)
        {
            return Err(err(
                413,
                "invalid_env",
                "NAME=value can have at most 65535 bytes for each variable on this backend",
            ));
        }
        let mut attempts = 0..PLAN_ATTEMPTS;
        let mut planned: Option<(_, Arc<Plan>)> = input.volumes.is_empty().then(Default::default);
        let (admission, tpl, mut mounts) = loop {
            let admission = self.admission.lock().await;
            let existing = if key.is_empty() {
                None
            } else {
                self.boxes
                    .lock()
                    .await
                    .values()
                    .find(|b| b.key == key)
                    .map(|b| b.id.clone())
            };
            if let Some(sid) = existing {
                drop(admission);
                let (_lease, old) = self.checkout(&sid).await?;
                if old.hash != hash {
                    return Err(err(
                        409,
                        "idempotency_conflict",
                        "Same key used with a different request",
                    ));
                }
                if matches!(old.state.as_str(), "provisioning" | "deleting") {
                    return Err(err(
                        409,
                        "sandbox_busy",
                        "Previous attempt is being reconciled",
                    ));
                }
                let mut view = old.view(c);
                view["replayed"] = true.into();
                return Ok(Json(view).into_response());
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
            {
                let boxes = self.boxes.lock().await;
                unique(&boxes, &input.name, "")?;
                if occupied(&boxes) >= c.limits.max_sandboxes as usize
                    && !boxes.values().any(|b| b.standby)
                {
                    return Err(err(409, "capacity", "Sandbox limit reached"));
                }
                for m in input.volumes.values() {
                    self.volume_free(&boxes, &m.volume, m.share == "node")?;
                }
            }
            if let Some((mounts, plan)) = planned.take()
                && !plan.stale()
            {
                break (admission, tpl, mounts);
            }
            attempts.next().ok_or_else(volume_claimed)?;
            let plan =
                self.watch_volumes(input.volumes.values().map(|m| m.volume.clone()).collect());
            // Planning can wait for a long commit. Let other requests in, then check again.
            drop(admission);
            planned = Some((self.volumes.mounts(&input.volumes).await?, plan));
        };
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
        let mut disk = resource(
            input.disk_gb,
            t.map_or(0, |t| t.disk),
            c.limits.disk_quota_gb,
        );
        if c.limits.disk_quota_gb != 0 {
            if disk > c.limits.disk_quota_gb {
                return Err(err(
                    409,
                    "capacity",
                    "Disk reservation exceeds operator limit",
                ));
            }
            disk = disk.max(1);
        }
        let mut b = Sandbox {
            id: sid.clone(),
            backend: c.backend.clone(),
            name: input.name,
            template: t.map_or_else(|| c.template.clone(), |t| t.id.clone()),
            state: "provisioning".into(),
            key,
            hash,
            cpu: resource(input.cpu, t.map_or(0, |t| t.cpu), 2),
            ram: resource(input.ram_mb, t.map_or(0, |t| t.ram), 4096),
            disk,
            live_mounts: c.live_mounts,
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
            env_keys: Some(env.keys().cloned().collect()),
            env: if local { env.clone() } else { BTreeMap::new() },
            metadata: input.metadata,
            mounts: mounts.mounts,
            failures: mounts.failures,
            ..Default::default()
        };
        let warm = self
            .admit(
                &mut b,
                env.is_empty() && input.volumes.is_empty() && internet == c.internet,
            )
            .await?;
        let sid = b.id.clone();
        let _lease = b.gate.clone().lock_owned().await;
        if c.limits.disk_quota_gb > 0 {
            crate::backend::check_quota_driver().await?;
        }
        if warm.is_none() && !local {
            b.creating = now();
        }
        // Persist intent before creating any external resources.
        self.publish(&b).await?;
        // That row covers a crash. From here, `boot` records a create whose outcome is unknown.
        b.creating = 0;
        if warm.is_some() {
            self.pool_changed.notify_one();
        }
        drop(admission);
        let image = t.map_or(c.image.as_str(), |t| t.image.as_str());
        let entry = t.map_or("", |t| t.entrypoint.as_str());
        let result = async {
            if warm.is_none() {
                fs::create_dir_all(b.path(c).join("workspace"))?;
                if b.live_mounts {
                    mounts::prepare(c, &self.volumes, &b, &mut mounts.args).await?;
                }
                b.boot(c, image, entry, &env, &mounts.args, internet)
                    .await?;
            }
            if local || warm.is_some() {
                b.running();
                b.guest = warm.unwrap_or_default();
            }
            let exposed: Vec<_> = input
                .expose
                .iter()
                .map(|p| preview::expose(c, &mut b, p))
                .collect();
            self.publish(&b).await?;
            Ok::<_, crate::ApiError>(exposed)
        }
        .await;
        let exposed = match result {
            Ok(v) => v,
            Err(e) => {
                eprintln!(
                    "{}",
                    json!({"event":"provision_failed","id":sid,"code":e.code})
                );
                let _ = self.remove(&mut b).await;
                return Err(e);
            }
        };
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
                !b.standby
                    && keep("state", &b.state)
                    && keep("runtime", &b.backend)
                    && keep("name", &b.name)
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
        if matches!(rest.first(), Some(&"processes" | &"terminal")) {
            return self.process_route(req, sid, rest).await;
        }
        if matches!(rest.first(), Some(&"exec") | Some(&"files")) {
            let resume = rest == ["exec"] && query(&req).get("resume").is_some_and(|s| s == "true");
            // Admit before reading the body, which can be a 16 MiB file.
            let mut held = self.helpers(sid).await?.admit(&self.guest_memory).await?;
            let mut op = guest::operation(req, &rest.join("/"), &mut held).await?;
            let (cmd, token, session) = {
                let (_lease, mut b) = self.checkout(sid).await?;
                self.access(&mut b, resume).await?;
                op.apply_env(&b.env_delta);
                let session = if b.backend == "docker" {
                    Some((b.guest.clone(), b.container_target()?))
                } else {
                    None
                };
                (b.command(c)?, b.token.clone(), session)
            };
            return guest::run(cmd, token, op, session, held).await;
        }
        if let ["volumes", target] = rest
            && matches!(c.backend.as_str(), "docker" | "gvisor" | "kata" | "podman")
        {
            return self.mount_route(req, sid, target).await;
        }
        let params = query(&req);
        let body: Value =
            if method == "PATCH" || (method == "POST" && rest.first() == Some(&"expose")) {
                read_json(req, false).await?
            } else {
                Value::Null
            };
        let (_lease, mut b) = self.checkout(sid).await?;
        if matches!(b.state.as_str(), "deleting" | "provisioning") && method != "DELETE" {
            return Err(err(409, "sandbox_busy", "Sandbox is being reconciled"));
        }
        if b.backend != "local"
            && (method == "GET"
                || matches!(
                    rest,
                    ["start" | "resume" | "restart" | "stop" | "archive" | "pause" | "expose"]
                ))
        {
            self.refresh(&mut b, method == "GET" || rest == ["expose"])
                .await?;
        }
        let _admission = if method == "PATCH" && rest.is_empty() {
            Some(self.admission.lock().await)
        } else {
            None
        };
        let mut answer = None;
        match (method, rest) {
            ("GET", ["metrics"]) => {
                drop(_lease);
                return Ok(Json(b.metrics().await?).into_response());
            }
            ("GET", ["logs"]) if b.backend != "local" => {
                return Ok(Json(b.logs(&params).await?).into_response());
            }
            ("PATCH", ["env"]) => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct EnvPatch {
                    env: BTreeMap<String, Option<String>>,
                }
                let patch: EnvPatch = serde_json::from_value(body)?;
                for (key, value) in patch.env {
                    if !valid_variable(
                        &key,
                        value.as_deref().unwrap_or_default(),
                        b.backend == "local",
                    ) {
                        return Err(err(400, "invalid_env", "Invalid environment"));
                    }
                    b.env_delta.insert(key, value);
                }
                if serde_json::to_vec(&b.env_delta)?.len() > 96 << 10 {
                    return Err(err(413, "invalid_env", "Environment update too large"));
                }
                if b.env_keys.is_none() {
                    // v0.6 Docker rows omitted the initial key names. Never retrieve values.
                    b.env_keys = Some(if b.backend == "local" {
                        b.env.keys().cloned().collect()
                    } else {
                        b.container_env_keys().await?
                    });
                }
                let mut keys = b.env_keys.clone().unwrap_or_default();
                for (key, value) in &b.env_delta {
                    if value.is_some() {
                        keys.insert(key.clone());
                    } else {
                        keys.remove(key);
                    }
                }
                answer = Some(
                    json!({"id":sid,"env_var_keys":keys,"applies":"new_commands",
                    "detail":"Applies to new exec, process and terminal commands. The container entrypoint keeps its original environment."}),
                );
            }
            ("GET", [] | ["volumes"]) => {
                return Ok(Json(if rest.is_empty() {
                    b.view(c)
                } else {
                    json!({"mounts":b.mounts})
                })
                .into_response());
            }
            ("DELETE", []) => {
                self.remove(&mut b).await?;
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
                    unique(&*self.boxes.lock().await, &b.name, &b.id)?;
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
                self.publish(&b).await?;
                b.start().await?;
            }
            ("POST", ["pause"]) if b.backend != "local" => {
                if !b.paused {
                    b.ready()?;
                    b.transition("pause").await?;
                    b.stopped(true);
                }
            }
            ("POST", ["expose"]) if matches!(b.backend.as_str(), "docker" | "gvisor" | "kata") => {
                let p: Exposure = serde_json::from_value(body)?;
                if !p.valid() {
                    return Err(unsupported());
                }
                b.ready()?;
                answer = Some(preview::expose(c, &mut b, &p));
            }
            ("POST", ["expose", "revoke"]) => {
                preview::revoke(c, &mut b, body["token"].as_str().unwrap_or_default())?;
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
        self.publish(&b).await?;
        Ok(Json(answer.unwrap_or_else(|| b.view(c))).into_response())
    }
}

#[test]
fn transient_inspection_failure_preserves_running_commands() {
    let mut b = Sandbox::default();
    b.running();
    let active = b.token.clone();
    b.state = "unavailable".into();
    b.observed(true);
    assert_eq!(b.state, "running");
    assert!(!active.is_cancelled());
    b.observed(false);
    assert!(active.is_cancelled());
    b.observed(true);
    assert!(!b.token.is_cancelled());
}

#[tokio::test]
async fn a_full_disk_does_not_keep_the_claims_of_a_lost_create() {
    let dir = tempfile::tempdir().unwrap();
    let app = App::test(Config::test(dir.path().to_owned())).await;
    // The store belongs to Docker, so it rejects this row as a full disk would. Local sandboxes
    // have no container, so nothing here reaches an engine.
    let mut b = Sandbox {
        id: "sbx_lost".into(),
        backend: "local".into(),
        name: "mine".into(),
        cpu: 2,
        mounts: vec![json!({"volume_name":"demo"})],
        creating: now(),
        ..Default::default()
    };
    app.remove(&mut b).await.unwrap();
    let boxes = app.boxes.lock().await;
    assert!(unique(&boxes, "mine", "").is_ok());
    assert!(app.volume_free(&boxes, "demo", false).is_ok());
    assert_eq!(app.reserved(&boxes), (0, 0));
}

#[tokio::test]
async fn only_the_newest_lost_creates_are_kept() {
    let dir = tempfile::tempdir().unwrap();
    let app = App::test(Config::test(dir.path().to_owned())).await;
    for i in 0..70 {
        let mut b = Sandbox {
            id: format!("sbx_{i}"),
            backend: "local".into(),
            creating: now() - 1000 + i,
            ..Default::default()
        };
        app.remove(&mut b).await.unwrap();
    }
    let boxes = app.boxes.lock().await;
    assert_eq!(boxes.len(), 64);
    assert!(!boxes.contains_key("sbx_5") && boxes.contains_key("sbx_6"));
}
