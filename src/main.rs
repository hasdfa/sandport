mod admin;
mod api;
mod backend;
mod backup;
mod config;
mod egress;
mod guest;
mod image;
mod local;
mod mounts;
mod preview;
mod processes;
mod sandbox;
mod store;
mod templates;
mod volumes;

use axum::{
    Json, Router,
    body::{Body, Bytes, to_bytes},
    extract::Request,
    http::{HeaderValue, StatusCode},
    response::{IntoResponse, Response},
};
use axum_server::tls_rustls::{RustlsConfig, from_tcp_rustls};
use backend::docker;
use clap::Parser;
use config::{Args, Config};
use hyper_util::rt::TokioTimer;
use sandbox::Sandbox;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::json;
use std::{
    collections::HashMap,
    io,
    net::{SocketAddr, TcpListener},
    path::Path,
    sync::Arc,
    time::Duration,
};
use subtle::ConstantTimeEq;
use templates::Templates;
use tokio::{
    signal::unix::{SignalKind, signal},
    sync::Mutex,
};
use tokio_util::task::TaskTracker;
use volumes::Volumes;

// Longer than common client keep-alive pools, so an idle client closes its connection first.
const IDLE: Duration = Duration::from_secs(120);

struct App {
    config: Config,
    boxes: Mutex<HashMap<String, Sandbox>>,
    // Reserve unique names and volume claims before doing slow backend work.
    admission: Mutex<()>,
    claims: std::sync::Mutex<sandbox::Claims>,
    events: std::sync::atomic::AtomicU64,
    pool_changed: tokio::sync::Notify,
    guest_memory: Arc<tokio::sync::Semaphore>,
    lifecycle: TaskTracker,
    templates: Templates,
    volumes: Volumes,
}

#[cfg(test)]
impl App {
    async fn test(config: Config) -> Arc<Self> {
        // Isolated backends look for leftover builders at startup. Unit tests must not reach an engine.
        let offline = Config {
            backend: "docker".into(),
            ..config.clone()
        };
        Arc::new(Self {
            templates: Templates::new(&offline).await.unwrap(),
            volumes: Volumes::new(&config).unwrap(),
            config,
            boxes: Default::default(),
            admission: Default::default(),
            claims: Default::default(),
            events: Default::default(),
            pool_changed: Default::default(),
            guest_memory: guest::budget(1024),
            lifecycle: TaskTracker::new(),
        })
    }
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
        let mut res = (
            StatusCode::from_u16(self.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            Json(json!({"code":self.code,"error":self.message})),
        )
            .into_response();
        if self.status == 429 {
            res.headers_mut()
                .insert("retry-after", HeaderValue::from_static("5"));
        }
        res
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
// `other` says what any failure except a stalled body means to the caller.
fn body_error(e: axum::Error, other: ApiError) -> ApiError {
    let mut causes = std::iter::successors(Some(&e as &dyn std::error::Error), |e| e.source());
    if causes.any(|e| e.is::<tokio::time::error::Elapsed>()) {
        return err(408, "request_timeout", "The request body stopped arriving");
    }
    other
}
async fn receive(body: Body) -> Result<Bytes> {
    let large = err(413, "payload_too_large", "Maximum JSON size is 2 MiB");
    to_bytes(body, 2 << 20)
        .await
        .map_err(|e| body_error(e, large))
}
// A slow client can take minutes to send its body. Receive it before taking a claim or reservation.
async fn buffered(req: Request) -> Result<Request> {
    let (parts, body) = req.into_parts();
    Ok(Request::from_parts(parts, receive(body).await?.into()))
}
async fn read_json<T: DeserializeOwned>(req: Request, optional: bool) -> Result<T> {
    let buf = receive(req.into_body()).await?;
    Ok(serde_json::from_slice(if optional && buf.is_empty() {
        b"{}"
    } else {
        &buf
    })?)
}
fn save_json(path: &Path, data: &impl Serialize) -> Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
    serde_json::to_writer(&mut file, data)?;
    file.as_file().sync_all()?;
    file.persist(path).map_err(|e| e.error)?;
    std::fs::File::open(path.parent().unwrap())?.sync_all()?;
    Ok(())
}

// Accepted connections inherit the probes, which end a response to a client that vanished.
fn listen(address: SocketAddr) -> io::Result<TcpListener> {
    let listener = TcpListener::bind(address)?;
    // The standard library queues only 128 connections in musl builds.
    rustix::net::listen(&listener, 1024)?;
    listener.set_nonblocking(true)?;
    preview::probe(&listener)?;
    Ok(listener)
}

// Hyper ignores its idle limits without a timer, so silent peers would hold descriptors forever.
fn tune<A: axum_server::Address, T>(server: &mut axum_server::Server<A, T>) {
    let http = server.http_builder();
    http.http1()
        .timer(TokioTimer::new())
        .header_read_timeout(IDLE);
    http.http2()
        .timer(TokioTimer::new())
        .keep_alive_interval(IDLE);
}

fn main() -> io::Result<()> {
    let mut argv = std::env::args_os();
    let program = argv.next().unwrap_or_default();
    let flag = argv.next();
    if program == "/.sandport" && flag.as_deref() == Some(std::ffi::OsStr::new("--mount-status")) {
        return mounts::guest_status(&argv.next().unwrap_or_default().to_string_lossy());
    }
    if program == "/.sandport" && flag.as_deref() == Some(std::ffi::OsStr::new("--egress-probe")) {
        let host = argv
            .next()
            .and_then(|s| s.to_str()?.parse().ok())
            .ok_or_else(|| io::Error::other("Missing egress probe listener address"))?;
        let target = argv
            .next()
            .and_then(|s| s.to_str()?.parse().ok())
            .ok_or_else(|| io::Error::other("Missing egress probe forwarding target"))?;
        let result = egress::guest_probe(host, target);
        if result.as_ref().is_err_and(|e| {
            matches!(
                e.kind(),
                io::ErrorKind::NetworkUnreachable | io::ErrorKind::HostUnreachable
            )
        }) {
            std::process::exit(egress::PROBE_NO_ROUTE);
        }
        return result;
    }
    if program == "/.sandport" && flag.as_deref() == Some(std::ffi::OsStr::new("--unpack")) {
        let mut path = || {
            argv.next()
                .ok_or_else(|| io::Error::other("Missing build context path"))
        };
        return image::unpack_context(Path::new(&path()?), Path::new(&path()?));
    }
    if let Some(flag) = flag
        && argv.next().is_none()
    {
        if program == "/.sandport" {
            if flag == "--guest" {
                return guest::serve();
            }
            if flag == "--guest-session" {
                return guest::serve_session();
            }
            if flag == "--kernel-release" {
                println!("{}", rustix::system::uname().release().to_string_lossy());
                return Ok(());
            }
            if flag == "--empty-trash" {
                // The helper must also stop in time if the server that started it is gone.
                std::thread::spawn(|| {
                    std::thread::sleep(local::TURN);
                    std::process::exit(local::UNFINISHED);
                });
                let result = local::empty(Path::new(local::TRASH));
                if matches!(&result, Err(e) if e.kind() == io::ErrorKind::DirectoryNotEmpty) {
                    std::process::exit(local::UNFINISHED);
                }
                return result;
            }
            if flag == "--idle" {
                loop {
                    std::thread::park();
                }
            }
        }
        if flag == "--local" || flag == "--probe" {
            return local::run(flag == "--probe");
        }
    }

    let mut argv = std::env::args().collect::<Vec<_>>();
    if argv.get(1).is_some_and(|s| s == "serve") {
        argv.remove(1);
    }
    let mut args = Args::parse_from(argv.into_iter().map(|s| {
        if s.starts_with('-') && !s.starts_with("--") && s.len() > 2 {
            format!("-{s}")
        } else {
            s
        }
    }));
    let key = std::env::var("SANDPORT_KEY").unwrap_or_default();
    let database = match std::env::var("SANDPORT_DATABASE_URL") {
        Ok(url) => url,
        Err(std::env::VarError::NotPresent) => "sqlite".to_owned(),
        Err(_) => return Err(io::Error::other("Invalid SANDPORT_DATABASE_URL")),
    };
    // SAFETY: no runtime or other threads exist yet. Docker children must never inherit the service key.
    unsafe {
        std::env::remove_var("SANDPORT_KEY");
        std::env::remove_var("SANDPORT_DATABASE_URL");
    }
    if let Some(action) = args.action.take() {
        match action {
            admin::Action::Firewall(firewall) => return firewall.run(),
            admin::Action::Backup { archive, data } => {
                args.data = data;
                args.backup = Some(archive);
            }
            admin::Action::Restore { archive, data } => {
                args.data = data;
                args.restore = Some(archive);
            }
            admin::Action::VerifyBackup { archive } => args.verify_backup = Some(archive),
            action => return admin::run(action, key),
        }
    }
    if let Some(archive) = &args.verify_backup {
        return backup::verify(archive);
    }
    if let Some(archive) = &args.backup {
        let (dir, _lock) = config::lock_directory(&args)?;
        let db = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(store::snapshot(&dir, &database))?;
        return backup::create_from(&dir, archive, db.as_ref().map_or(&dir, |t| t.path()));
    }
    if let Some(archive) = &args.restore {
        let (dir, _lock) = config::lock_directory(&args)?;
        return backup::restore(&dir, archive);
    }

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(serve(args, key, database))
}

async fn serve(args: Args, key: String, database: String) -> io::Result<()> {
    local::check_kernel()?;
    let (config, _lock) = config::init(&args, key, &database).await?;
    drop(database);
    if args.require_egress_filter {
        backend::network::probe(&config, args.docker_subnet.unwrap()).await?;
    }
    let templates = Templates::new(&config)
        .await
        .map_err(|e| io::Error::other(e.message))?;
    backend::cleaner::configure(&config);
    let volumes = Volumes::new(&config).map_err(|e| io::Error::other(e.message))?;
    let boxes = sandbox::load(&config, &volumes, args.require_egress_filter)
        .await
        .map_err(|e| io::Error::other(e.message))?;
    let app = Arc::new(App {
        config,
        templates,
        volumes,
        boxes: Mutex::new(boxes),
        admission: Mutex::new(()),
        claims: Default::default(),
        events: Default::default(),
        pool_changed: Default::default(),
        guest_memory: guest::budget(args.guest_memory_mb),
        lifecycle: TaskTracker::new(),
    });
    let events = tokio::spawn(app.clone().watch_events());
    let metrics = tokio::spawn(app.clone().collect_metrics());
    let shutdown = tokio_util::sync::CancellationToken::new();
    let pool = tokio::spawn(app.clone().warm_pool(shutdown.clone()));
    let reap = app.clone();
    let sweep = tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(10)).await;
            reap.sweep().await;
        }
    });
    let router = Router::new().fallback(api::route).with_state(app.clone());
    let handle = axum_server::Handle::new();
    let drain = handle.clone();
    let mut term = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    tokio::spawn(async move {
        tokio::select! { _ = term.recv() => (), _ = interrupt.recv() => () }
        eprintln!("{}", json!({"event":"shutdown_requested"}));
        processes::shutdown();
        drain.graceful_shutdown(Some(Duration::from_secs(30)));
    });
    eprintln!(
        "{}",
        json!({"event":"starting","database":app.config.store.engine(),"backend":app.config.backend,"listen":args.listen,"version":env!("CARGO_PKG_VERSION")})
    );
    let serving = async {
        if let (Some(cert), Some(key)) = (args.tls_cert, args.tls_key) {
            let tls = RustlsConfig::from_pem_file(cert, key).await?;
            let mut server = from_tcp_rustls(listen(args.listen)?, tls)?.handle(handle);
            tune(&mut server);
            server.serve(router.into_make_service()).await
        } else {
            let mut server = axum_server::from_tcp(listen(args.listen)?)?.handle(handle);
            tune(&mut server);
            server.serve(router.into_make_service()).await
        }
    };
    let result = tokio::select! {
        result=serving=>result,
        _=app.config.store.disconnected()=>return Err(io::Error::other("Lost PostgreSQL session lock. Stopping Sandport")),
    };
    sweep.abort();
    events.abort();
    metrics.abort();
    shutdown.cancel();
    let _ = sweep.await;
    app.lifecycle.close();
    let wait = tokio::time::timeout(Duration::from_secs(15), app.lifecycle.wait());
    let (drained, ()) = tokio::join!(wait, app.templates.drain());
    if drained.is_err() {
        eprintln!("{}", json!({"event":"lifecycle_drain_timeout"}));
    }
    if tokio::time::timeout(Duration::from_secs(30), pool)
        .await
        .is_err()
    {
        eprintln!("{}", json!({"event":"warm_pool_drain_timeout"}));
    }
    result
}
