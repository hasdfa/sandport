mod backend;
mod guest;
mod preview;
mod sandbox;
mod templates;
mod volumes;

use axum::{
    Json, Router,
    body::to_bytes,
    extract::{Request, State},
    http::{HeaderValue, StatusCode},
    response::{IntoResponse, Response},
};
use axum_server::tls_rustls::{RustlsConfig, bind_rustls};
use backend::docker;
use clap::Parser;
use sandbox::Sandbox;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::json;
use std::{
    collections::HashMap,
    fs::{self, File},
    io,
    net::SocketAddr,
    os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use subtle::ConstantTimeEq;
use templates::Templates;
use tokio::sync::Mutex;
use volumes::Volumes;

#[derive(Clone)]
struct Config {
    dir: PathBuf,
    key: String,
    backend: String,
    template: String,
    image: String,
    origin: String,
    builds: bool,
    internet: bool,
}

struct App {
    config: Config,
    boxes: Mutex<HashMap<String, Sandbox>>,
    templates: Templates,
    volumes: Volumes,
}

#[derive(Debug)]
struct ApiError {
    status: u16,
    code: &'static str,
    message: String,
}
type Result<T> = std::result::Result<T, ApiError>;

fn err(status: u16, code: &'static str, message: &str) -> ApiError {
    ApiError {
        status,
        code,
        message: message.to_owned(),
    }
}

fn unsupported() -> ApiError {
    err(
        501,
        "unsupported",
        "This operation is unavailable on this backend",
    )
}

impl From<io::Error> for ApiError {
    fn from(_: io::Error) -> Self {
        err(500, "storage_error", "Storage operation failed")
    }
}
impl From<serde_json::Error> for ApiError {
    fn from(_: serde_json::Error) -> Self {
        err(
            400,
            "invalid_request",
            "Invalid JSON or unsupported settings",
        )
    }
}
impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (
            StatusCode::from_u16(self.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            Json(json!({"code":self.code,"error":self.message})),
        )
            .into_response()
    }
}

fn id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}
fn equal(a: &str, b: &str) -> bool {
    a.as_bytes().ct_eq(b.as_bytes()).into()
}
fn query(req: &Request) -> HashMap<String, String> {
    let mut params = HashMap::new();
    for (name, value) in url::form_urlencoded::parse(req.uri().query().unwrap_or("").as_bytes()) {
        params
            .entry(name.into_owned())
            .or_insert_with(|| value.into_owned());
    }
    params
}
fn header<'a>(req: &'a Request, name: &str) -> &'a str {
    req.headers()
        .get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
}
async fn read_json<T: DeserializeOwned>(req: Request, optional: bool) -> Result<T> {
    let buf = to_bytes(req.into_body(), 2 << 20)
        .await
        .map_err(|_| err(413, "payload_too_large", "Maximum JSON size is 2 MiB"))?;
    Ok(serde_json::from_slice(if optional && buf.is_empty() {
        b"{}"
    } else {
        &buf
    })?)
}
fn save_json(path: &Path, data: &impl Serialize) -> Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
    serde_json::to_writer(&mut file, data)?;
    file.persist(path).map_err(|e| e.error)?;
    Ok(())
}

async fn route(State(app): State<Arc<App>>, req: Request) -> Response {
    let mut reply = app.dispatch(req).await.into_response();
    reply
        .headers_mut()
        .insert("cache-control", HeaderValue::from_static("no-store"));
    reply
}
impl App {
    async fn dispatch(&self, req: Request) -> Result<Response> {
        let c = &self.config;
        let method = req.method().as_str();
        let path = req.uri().path().to_owned();
        if method == "GET" && path == "/healthz" {
            return Ok(Json(json!({"status":"ok","backend":c.backend})).into_response());
        }
        let parts: Vec<_> = path.trim_start_matches('/').split('/').collect();
        if c.backend == "docker" {
            if let ["preview", sid, p, ..] = parts.as_slice() {
                let denied = || err(403, "invalid_preview_token", "Preview access denied");
                let port = p.parse::<u16>().map_err(|_| denied())?;
                let q = query(&req);
                let token = q.get("t").map(String::as_str).unwrap_or_else(|| {
                    let t = header(&req, "x-pt-token");
                    if t.is_empty() {
                        header(&req, "x-pt-preview-token")
                    } else {
                        t
                    }
                });
                let ip = {
                    let mut boxes = self.boxes.lock().await;
                    let b = boxes.get_mut(*sid).ok_or_else(denied)?;
                    if !preview::valid_preview(c, b, port, token) {
                        return Err(denied());
                    }
                    b.access(c, b.resume).await?;
                    b.ip.clone()
                };
                return preview::forward(c, &ip, port, req).await;
            }
            if method == "PUT"
                && matches!(parts.as_slice(), ["upload", _])
                && path.starts_with("/upload/")
            {
                return self.templates.handle(req).await;
            }
        }
        if !equal(header(&req, "authorization"), &format!("Bearer {}", c.key)) {
            return Err(err(401, "unauthorized", "A valid bearer token is required"));
        }
        match (method, parts.as_slice()) {
            ("GET", ["v1", "runtimes"]) => Ok(Json(json!([c.backend])).into_response()),
            ("GET", ["v1", "regions"]) => Ok(Json(
                json!([{"region":"local","label":"Local","gpuAvailable":false,"api_url":c.origin}]),
            )
            .into_response()),
            (_, ["v1", "templates", ..]) => {
                let _guard = if method == "DELETE" {
                    Some(self.boxes.lock().await)
                } else {
                    None
                };
                self.templates.handle(req).await
            }
            ("DELETE", ["v1", "volumes", name]) if c.backend == "docker" => {
                let boxes = self.boxes.lock().await;
                self.volumes
                    .handle(req, sandbox::busy(&boxes, name, false))
                    .await
            }
            (_, ["v1", "volumes", ..]) if c.backend == "docker" => {
                self.volumes.handle(req, false).await
            }
            (_, ["v1", "sandboxes", rest @ ..]) => self.sandboxes(req, rest).await,
            _ => Err(unsupported()),
        }
    }
}

#[derive(Parser)]
#[command(
    version,
    about = "Sandport Linux sandbox API. Set SANDPORT_KEY to a fresh service secret."
)]
struct Args {
    #[arg(long, default_value = "127.0.0.1:8787")]
    listen: SocketAddr,
    #[arg(long)]
    origin: Option<String>,
    #[arg(long, default_value = "./sandport-data")]
    data: PathBuf,
    #[arg(long, default_value="docker",value_parser=["local","docker"])]
    backend: String,
    #[arg(long, default_value = "alpine:3.22")]
    image: String,
    #[arg(long, default_value = "default")]
    template: String,
    #[arg(long)]
    builds: bool,
    #[arg(long)]
    internet: bool,
    #[arg(long, requires = "tls_key")]
    tls_cert: Option<PathBuf>,
    #[arg(long, requires = "tls_cert")]
    tls_key: Option<PathBuf>,
}

fn init(args: &Args, key: String) -> io::Result<(Config, File)> {
    let invalid = |s| io::Error::new(io::ErrorKind::InvalidInput, s);
    if key.len() < 24 {
        return Err(invalid(
            "Set SANDPORT_KEY to a random secret of at least 24 characters",
        ));
    }
    if args.backend == "local" && (args.builds || args.internet) {
        return Err(invalid("Local supports neither builds nor internet access"));
    }
    if args.image.is_empty() || args.image.starts_with('-') || args.template.is_empty() {
        return Err(invalid("Invalid image or template"));
    }
    let scheme = if args.tls_cert.is_some() {
        "https"
    } else {
        "http"
    };
    let origin = match &args.origin {
        Some(s) => s.trim_end_matches('/').to_owned(),
        None if args.listen.ip().is_loopback() => format!("{scheme}://{}", args.listen),
        None => return Err(invalid("Specify -origin for non-loopback listeners")),
    };
    let bad_origin = || invalid("Use an absolute HTTP(S) origin with no path");
    let url = url::Url::parse(&origin).map_err(|_| bad_origin())?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.path() != "/"
    {
        return Err(bad_origin());
    }
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&args.data)?;
    let dir = fs::canonicalize(&args.data)?;
    let meta = dir.metadata()?;
    if !meta.is_dir()
        || meta.mode() & 0o077 != 0
        || meta.uid() != rustix::process::geteuid().as_raw()
    {
        return Err(invalid(
            "Data directory must be private and owned by the service user",
        ));
    }
    if dir
        .to_str()
        .is_none_or(|s| s.contains([',', '"', '\r', '\n']) || s.trim() != s)
    {
        return Err(invalid("Unsafe Docker mount path"));
    }
    let lock = File::open(&dir)?;
    lock.try_lock()
        .map_err(|_| invalid("Data directory is locked"))?;
    let mut helper = tempfile::NamedTempFile::new_in(&dir)?;
    io::Write::write_all(&mut helper, include_bytes!("../../dist/guest.bin"))?;
    helper
        .as_file()
        .set_permissions(fs::Permissions::from_mode(0o755))?;
    helper.persist(dir.join("guest")).map_err(|e| e.error)?;
    Ok((
        Config {
            dir,
            key,
            backend: args.backend.clone(),
            template: args.template.clone(),
            image: args.image.clone(),
            origin,
            builds: args.builds,
            internet: args.internet,
        },
        lock,
    ))
}

fn main() -> io::Result<()> {
    let args = Args::parse_from(std::env::args().map(|s| {
        if s.starts_with('-') && !s.starts_with("--") {
            format!("-{s}")
        } else {
            s
        }
    }));
    let key = std::env::var("SANDPORT_KEY").unwrap_or_default();
    // SAFETY: no runtime or other threads exist yet. Docker children must never inherit the service key.
    unsafe { std::env::remove_var("SANDPORT_KEY") };
    let (config, _lock) = init(&args, key)?;
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let templates = Templates::new(&config)
                .await
                .map_err(|e| io::Error::other(e.message))?;
            let volumes = Volumes::new(&config).map_err(|e| io::Error::other(e.message))?;
            let boxes = sandbox::load(&config)
                .await
                .map_err(|e| io::Error::other(e.message))?;
            let app = Arc::new(App {
                config,
                templates,
                volumes,
                boxes: Mutex::new(boxes),
            });
            let reap = app.clone();
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_secs(10)).await;
                    reap.sweep().await;
                }
            });
            let router = Router::new().fallback(route).with_state(app);
            println!(
                "Sandport ({}, Rust) listening at {}",
                args.backend, args.listen
            );
            if let (Some(cert), Some(key)) = (args.tls_cert, args.tls_key) {
                let tls = RustlsConfig::from_pem_file(cert, key).await?;
                bind_rustls(args.listen, tls)
                    .serve(router.into_make_service())
                    .await
            } else {
                let listener = tokio::net::TcpListener::bind(args.listen).await?;
                axum::serve(listener, router).await
            }
        })
}
