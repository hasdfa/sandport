mod api;
mod backend;
mod config;
mod guest;
mod local;
mod preview;
mod sandbox;
mod templates;
mod volumes;

use axum::{
    Json, Router,
    body::to_bytes,
    extract::Request,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use axum_server::tls_rustls::{RustlsConfig, bind_rustls};
use backend::docker;
use clap::Parser;
use config::{Args, Config};
use sandbox::Sandbox;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::json;
use std::{collections::HashMap, io, path::Path, sync::Arc, time::Duration};
use subtle::ConstantTimeEq;
use templates::Templates;
use tokio::sync::Mutex;
use volumes::Volumes;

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

fn main() -> io::Result<()> {
    let mut argv = std::env::args_os();
    let program = argv.next().unwrap_or_default();
    if let Some(flag) = argv.next()
        && argv.next().is_none()
    {
        if program == "/.sandport" {
            if flag == "--guest" {
                return guest::serve();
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

    let args = Args::parse_from(std::env::args().map(|s| {
        if s.starts_with('-') && !s.starts_with("--") && s.len() > 2 {
            format!("-{s}")
        } else {
            s
        }
    }));
    let key = std::env::var("SANDPORT_KEY").unwrap_or_default();
    // SAFETY: no runtime or other threads exist yet. Docker children must never inherit the service key.
    unsafe { std::env::remove_var("SANDPORT_KEY") };
    let (config, _lock) = config::init(&args, key)?;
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
            let router = Router::new().fallback(api::route).with_state(app.clone());
            println!(
                "Sandport ({}, Rust) listening at {}",
                app.config.backend, args.listen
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
