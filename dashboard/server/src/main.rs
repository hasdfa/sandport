mod assets;
mod auth;
mod config;
mod proxy;
mod terminal;
#[cfg(test)]
mod tests;

use axum::{
    Json, Router,
    body::{Body, to_bytes},
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use config::Config;
use serde::Deserialize;
use serde_json::json;
use std::{sync::Arc, time::Duration};
use tokio::sync::Semaphore;

const LOGIN_BODY_LIMIT: usize = 4 << 10;

pub struct App {
    config: Config,
    sessions: auth::Sessions,
    upstream: proxy::Upstream,
    terminals: Arc<Semaphore>,
}

impl App {
    pub fn new(config: Config, ttl: Duration) -> Self {
        Self {
            config,
            sessions: auth::Sessions::new(ttl),
            upstream: proxy::Upstream::new(),
            terminals: Arc::new(Semaphore::new(terminal::MAX_TERMINALS)),
        }
    }
}

#[derive(Debug)]
pub struct Error {
    status: StatusCode,
    code: &'static str,
    message: String,
}

pub fn err(status: u16, code: &'static str, message: impl Into<String>) -> Error {
    Error {
        status: StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        code,
        message: message.into(),
    }
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(json!({"code":self.code,"error":self.message})),
        )
            .into_response()
    }
}

#[tokio::main]
async fn main() {
    if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == "--version")
    {
        println!("sandport-dashboard {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    let config = match Config::from_vars(|k| std::env::var(k).ok()) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("sandport-dashboard: {e}");
            std::process::exit(2);
        }
    };
    let listener = match tokio::net::TcpListener::bind(config.listen).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!(
                "sandport-dashboard: cannot listen on {}: {e}",
                config.listen
            );
            std::process::exit(1);
        }
    };
    eprintln!(
        "{}",
        json!({"event":"listening","listen":config.listen.to_string(),"origins":config.origins,
            "upstream":config.upstream,"dist":config.dist})
    );
    let app = router(Arc::new(App::new(config, auth::SESSION_TTL)));
    if let Err(e) = axum::serve(listener, app)
        .with_graceful_shutdown(shutdown())
        .await
    {
        eprintln!("sandport-dashboard: {e}");
        std::process::exit(1);
    }
}

async fn shutdown() {
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .expect("SIGTERM handler");
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term.recv() => {}
    }
}

pub fn router(app: Arc<App>) -> Router {
    Router::new().fallback(handle).with_state(app)
}

async fn handle(State(app): State<Arc<App>>, req: Request) -> Response {
    let path = req.uri().path();
    let api = path == "/api" || path.starts_with("/api/");
    let terminal = terminal::sandbox(&req).map(str::to_owned);
    let mut res = match check(&app.config, &req, api, terminal.is_some()) {
        Err(e) => e.into_response(),
        Ok(()) if let Some(id) = terminal => terminal::open(app.clone(), &id, req)
            .await
            .unwrap_or_else(IntoResponse::into_response),
        Ok(()) if api => app
            .api(req)
            .await
            .unwrap_or_else(IntoResponse::into_response),
        Ok(()) => assets::serve(&app.config.dist, req.uri().path()).await,
    };
    security_headers(res.headers_mut(), api, app.config.secure);
    res
}

/// Host allowlist (DNS rebinding), custom header plus same-origin checks (CSRF).
/// Terminal WebSockets cannot send the header, so they require an exact Origin instead.
fn check(c: &Config, req: &Request, api: bool, terminal: bool) -> Result<(), Error> {
    let headers = req.headers();
    let value = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
    let host = value("host").unwrap_or_default().to_ascii_lowercase();
    if !c.hosts.contains(&host) {
        return Err(err(421, "invalid_host", "Unexpected Host header"));
    }
    let safe = matches!(*req.method(), Method::GET | Method::HEAD);
    if !api {
        return if safe {
            Ok(())
        } else {
            Err(err(405, "method_not_allowed", "Method not allowed"))
        };
    }
    if !terminal && value("x-sandport-dashboard") != Some("1") {
        return Err(err(
            403,
            "dashboard_header_required",
            "Send X-Sandport-Dashboard: 1",
        ));
    }
    if value("sec-fetch-site").is_some_and(|s| s != "same-origin") {
        return Err(err(403, "cross_origin", "Cross-origin request refused"));
    }
    match value("origin") {
        Some(o) if c.origins.iter().any(|a| a == o) => Ok(()),
        None if safe && !terminal => Ok(()),
        _ => Err(err(403, "cross_origin", "Cross-origin request refused")),
    }
}

fn security_headers(h: &mut HeaderMap, api: bool, secure: bool) {
    let csp = if api {
        "default-src 'none'; frame-ancestors 'none'; sandbox"
    } else {
        // Charts render inline styles; scripts stay limited to bundled same-origin files.
        "default-src 'none'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; \
         font-src 'self'; connect-src 'self'; manifest-src 'self'; base-uri 'none'; form-action 'none'; \
         frame-ancestors 'none'"
    };
    let pairs = [
        ("content-security-policy", csp),
        ("x-content-type-options", "nosniff"),
        ("x-frame-options", "DENY"),
        ("referrer-policy", "no-referrer"),
        ("cross-origin-opener-policy", "same-origin"),
        ("cross-origin-resource-policy", "same-origin"),
        (
            "permissions-policy",
            "camera=(), microphone=(), geolocation=(), payment=(), usb=()",
        ),
    ];
    for (k, v) in pairs {
        h.insert(k, HeaderValue::from_static(v));
    }
    if secure {
        h.insert(
            header::STRICT_TRANSPORT_SECURITY,
            HeaderValue::from_static("max-age=31536000"),
        );
    }
    if api {
        h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Login {
    password: String,
}

impl App {
    async fn api(&self, req: Request) -> Result<Response, Error> {
        let path = req.uri().path().to_owned();
        let method = req.method().clone();
        let secure = self.config.secure;
        let token = auth::read_cookie(req.headers(), secure).map(str::to_owned);
        match (method, path.as_str()) {
            (Method::POST, "/api/login") => {
                if self.sessions.throttled() {
                    return Err(err(429, "login_throttled", "Too many failed logins"));
                }
                let body = json_body(req, LOGIN_BODY_LIMIT).await?;
                let login: Login = serde_json::from_slice(&body)
                    .map_err(|_| err(400, "invalid_request", "Expected {\"password\":\"…\"}"))?;
                if !auth::password_matches(&self.config.password, &login.password) {
                    self.sessions.record_failure();
                    return Err(err(401, "invalid_password", "Invalid password"));
                }
                self.sessions.remove(token.as_deref());
                let fresh = self.sessions.create();
                Ok(session_reply(
                    true,
                    auth::set_cookie(secure, Some(&fresh), self.sessions.ttl()),
                ))
            }
            (Method::GET, "/api/session") => {
                let ok = self.sessions.valid(token.as_deref());
                Ok(Json(json!({"authenticated":ok})).into_response())
            }
            (Method::POST, "/api/logout") => {
                self.sessions.remove(token.as_deref());
                Ok(session_reply(
                    false,
                    auth::set_cookie(secure, None, Duration::ZERO),
                ))
            }
            (_, "/api/login" | "/api/session" | "/api/logout") => {
                Err(err(405, "method_not_allowed", "Method not allowed"))
            }
            (_, p) if p.starts_with("/api/v1/") => {
                if !self.sessions.valid(token.as_deref()) {
                    return Err(err(401, "unauthenticated", "Log in to the dashboard"));
                }
                proxy::forward(self, req).await
            }
            _ => Err(err(404, "not_found", "Unknown dashboard API route")),
        }
    }
}

fn session_reply(authenticated: bool, cookie: String) -> Response {
    let mut res = Json(json!({"authenticated":authenticated})).into_response();
    if let Ok(v) = HeaderValue::from_str(&cookie) {
        res.headers_mut().insert(header::SET_COOKIE, v);
    }
    res
}

/// Reads a bounded body and requires a JSON content type whenever one is present.
pub async fn json_body(req: Request, limit: usize) -> Result<axum::body::Bytes, Error> {
    let json = req
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("application/json"));
    let body: Body = req.into_body();
    let bytes = to_bytes(body, limit)
        .await
        .map_err(|_| err(413, "payload_too_large", "Request body too large"))?;
    if !bytes.is_empty() && !json {
        return Err(err(415, "unsupported_media_type", "Send application/json"));
    }
    Ok(bytes)
}
