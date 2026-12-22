//! Browser WebSocket bridge to a sandbox terminal. Browsers cannot set custom headers on a
//! WebSocket, so this one route relies on the exact Origin, the cookie and a fixed subprotocol.

use crate::{App, Error, err, proxy};
use axum::{
    body::Bytes,
    extract::{
        FromRequestParts, Request,
        ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade, close_code},
    },
    http::{Method, StatusCode, header},
    response::Response,
};
use futures_util::{SinkExt, StreamExt};
use http_body_util::Full;
use hyper_util::rt::TokioIo;
use serde::Deserialize;
use serde_json::json;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    sync::{OwnedSemaphorePermit, watch},
    time::timeout,
};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{
        Message as Up,
        handshake::{client::generate_key, derive_accept_key},
        protocol::{Role, WebSocketConfig},
    },
};

pub const PROTOCOL: &str = "sandport.terminal.v1";
pub const MAX_TERMINALS: usize = 8;
/// Matches Sandport's terminal input limit and output chunk size.
const MAX_MESSAGE: usize = 64 << 10;
const MAX_RESIZE: usize = 256;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const SEND_TIMEOUT: Duration = Duration::from_secs(10);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(1);
const PING: Duration = Duration::from_secs(30);
/// Either peer must send something, at least a pong, within this window.
const IDLE: Duration = Duration::from_secs(75);

type Upstream = WebSocketStream<TokioIo<hyper::upgrade::Upgraded>>;

/// The sandbox ID when `req` is a WebSocket upgrade for exactly `/api/v1/sandboxes/<id>/terminal`.
pub fn sandbox(req: &Request) -> Option<&str> {
    let upgrade = req
        .headers()
        .get(header::UPGRADE)
        .is_some_and(|v| v.as_bytes().eq_ignore_ascii_case(b"websocket"));
    if req.method() != Method::GET || req.uri().query().is_some() || !upgrade {
        return None;
    }
    let rest = req.uri().path().strip_prefix("/api/v1/sandboxes/")?;
    let (id, tail) = rest.split_once('/')?;
    (tail == "terminal" && proxy::ident(id)).then_some(id)
}

/// Authenticates, opens the upstream terminal, then upgrades the browser connection.
/// Host and Origin were already checked by `crate::check`.
pub async fn open(app: Arc<App>, id: &str, req: Request) -> Result<Response, Error> {
    let token = crate::auth::read_cookie(req.headers(), app.config.secure).map(str::to_owned);
    // Subscribe first so a sign-out racing this handshake is still observed.
    let revoked = app.sessions.revocations();
    let expiry = app
        .sessions
        .expiry(token.as_deref())
        .ok_or_else(|| err(401, "unauthenticated", "Log in to the dashboard"))?;
    let (mut parts, _) = req.into_parts();
    let ws = WebSocketUpgrade::from_request_parts(&mut parts, &())
        .await
        .map_err(|_| err(400, "invalid_upgrade", "Expected a WebSocket upgrade"))?
        .protocols([PROTOCOL]);
    if ws.selected_protocol().is_none() {
        return Err(err(
            400,
            "subprotocol_required",
            format!("Request the {PROTOCOL} WebSocket subprotocol"),
        ));
    }
    let permit = app.terminals.clone().try_acquire_owned().map_err(|_| {
        err(
            503,
            "too_many_terminals",
            "Too many open dashboard terminals",
        )
    })?;
    let upstream = connect(&app, id).await?;
    let token = token.unwrap_or_default();
    Ok(ws
        .max_message_size(MAX_MESSAGE)
        .max_frame_size(MAX_MESSAGE)
        .on_upgrade(move |browser| bridge(app, token, expiry, revoked, browser, upstream, permit)))
}

async fn connect(app: &App, id: &str) -> Result<Upstream, Error> {
    let key = generate_key();
    let req = hyper::Request::get(format!(
        "{}/v1/sandboxes/{id}/terminal",
        app.config.upstream
    ))
    .header(header::AUTHORIZATION, format!("Bearer {}", app.config.key))
    .header(header::USER_AGENT, "sandport-dashboard")
    .header(header::CONNECTION, "upgrade")
    .header(header::UPGRADE, "websocket")
    .header(header::SEC_WEBSOCKET_VERSION, "13")
    .header(header::SEC_WEBSOCKET_KEY, &key)
    .body(Full::new(Bytes::new()))
    .map_err(|_| err(400, "invalid_request", "Invalid request target"))?;
    let handshake = async {
        let res = app
            .upstream
            .client
            .request(req)
            .await
            .map_err(|_| err(502, "upstream_unavailable", "Cannot reach Sandport"))?;
        match res.status() {
            StatusCode::SWITCHING_PROTOCOLS => {}
            StatusCode::UNAUTHORIZED => {
                return Err(err(
                    502,
                    "upstream_auth_failed",
                    "Sandport rejected the dashboard service key",
                ));
            }
            StatusCode::NOT_FOUND => {
                return Err(err(404, "sandbox_not_found", "Sandbox not found"));
            }
            StatusCode::CONFLICT => {
                return Err(err(
                    409,
                    "terminal_unavailable",
                    "The sandbox is not running or has no free process slots",
                ));
            }
            s => {
                return Err(err(
                    502,
                    "upstream_error",
                    format!("Sandport returned HTTP {}", s.as_u16()),
                ));
            }
        }
        let accepted = res
            .headers()
            .get(header::SEC_WEBSOCKET_ACCEPT)
            .is_some_and(|v| v.as_bytes() == derive_accept_key(key.as_bytes()).as_bytes());
        if !accepted {
            return Err(err(
                502,
                "invalid_upstream_response",
                "Sandport returned an invalid WebSocket handshake",
            ));
        }
        hyper::upgrade::on(res).await.map_err(|_| {
            err(
                502,
                "upstream_unavailable",
                "Sandport terminal disconnected",
            )
        })
    };
    let io = timeout(CONNECT_TIMEOUT, handshake)
        .await
        .map_err(|_| err(504, "upstream_timeout", "Sandport did not respond in time"))??;
    let config = WebSocketConfig::default()
        .max_message_size(Some(MAX_MESSAGE))
        .max_frame_size(Some(MAX_MESSAGE));
    Ok(WebSocketStream::from_raw_socket(TokioIo::new(io), Role::Client, Some(config)).await)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Resize {
    #[serde(rename = "type")]
    kind: String,
    cols: u16,
    rows: u16,
}

/// Accepts only `{"type":"resize","cols":1..=1000,"rows":1..=1000}` and re-encodes it.
fn resize(text: &str) -> Option<String> {
    let r: Resize = serde_json::from_str(text)
        .ok()
        .filter(|_| text.len() <= MAX_RESIZE)?;
    let ok = r.kind == "resize" && (1..=1000).contains(&r.cols) && (1..=1000).contains(&r.rows);
    ok.then(|| json!({"type":"resize","cols":r.cols,"rows":r.rows}).to_string())
}

/// Why the bridge stopped; sent to the browser as its close frame.
type Reason = (u16, &'static str);

async fn bridge(
    app: Arc<App>,
    token: String,
    expiry: Instant,
    mut revoked: watch::Receiver<()>,
    mut browser: WebSocket,
    mut upstream: Upstream,
    _permit: OwnedSemaphorePermit,
) {
    let mut ping = tokio::time::interval_at(tokio::time::Instant::now() + PING, PING);
    let expired = tokio::time::sleep_until(expiry.into());
    tokio::pin!(expired);
    let (mut browser_seen, mut upstream_seen) = (Instant::now(), Instant::now());
    let reason: Reason = loop {
        tokio::select! {
            msg = browser.recv() => {
                browser_seen = Instant::now();
                let out = match msg {
                    Some(Ok(Message::Binary(input))) => Up::Binary(input),
                    Some(Ok(Message::Text(text))) => match resize(&text) {
                        Some(command) => Up::text(command),
                        None => break (close_code::POLICY, "Send input as binary and resize as JSON text"),
                    },
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                    Some(Ok(Message::Close(_))) | None => break (close_code::NORMAL, "Browser closed"),
                    Some(Err(_)) => break (close_code::POLICY, "Invalid terminal message"),
                };
                if !matches!(timeout(SEND_TIMEOUT, upstream.send(out)).await, Ok(Ok(()))) {
                    break (close_code::ERROR, "Sandport terminal disconnected");
                }
            }
            msg = upstream.next() => {
                upstream_seen = Instant::now();
                let output = match msg {
                    Some(Ok(Up::Binary(output))) => output,
                    Some(Ok(Up::Ping(_) | Up::Pong(_) | Up::Frame(_))) => continue,
                    Some(Ok(Up::Close(_))) | None => break (close_code::NORMAL, "Terminal exited"),
                    Some(Ok(Up::Text(_))) => break (close_code::ERROR, "Invalid Sandport terminal message"),
                    Some(Err(_)) => {
                        break (close_code::ERROR, "Sandport terminal disconnected");
                    }
                };
                if !matches!(timeout(SEND_TIMEOUT, browser.send(Message::Binary(output))).await, Ok(Ok(()))) {
                    break (close_code::AWAY, "Browser stopped reading");
                }
            }
            _ = ping.tick() => {
                if browser_seen.elapsed() > IDLE || upstream_seen.elapsed() > IDLE {
                    break (close_code::AWAY, "Terminal connection timed out");
                }
                let sent = timeout(SEND_TIMEOUT, async {
                    browser.send(Message::Ping(Bytes::new())).await.is_ok()
                        && upstream.send(Up::Ping(Bytes::new())).await.is_ok()
                });
                if !matches!(sent.await, Ok(true)) {
                    break (close_code::AWAY, "Terminal connection timed out");
                }
            }
            changed = revoked.changed() => {
                if changed.is_err() || !app.sessions.valid(Some(&token)) {
                    break (close_code::POLICY, "Dashboard session ended");
                }
            }
            _ = &mut expired => break (close_code::POLICY, "Dashboard session expired"),
        }
    };
    // Closing the upstream socket cancels the terminal process inside the sandbox.
    let frame = CloseFrame {
        code: reason.0,
        reason: reason.1.into(),
    };
    let _ = timeout(CLOSE_TIMEOUT, browser.send(Message::Close(Some(frame)))).await;
    let _ = timeout(CLOSE_TIMEOUT, upstream.close(None)).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::Config, router};
    use axum::{Router, http::HeaderMap, routing::get};
    use tokio::net::TcpStream;
    use tokio_tungstenite::tungstenite::{
        self, client::IntoClientRequest, protocol::frame::coding::CloseCode,
    };

    const KEY: &str = "server-side-key";
    const ORIGIN: &str = "http://127.0.0.1:8788";
    const URL: &str = "ws://127.0.0.1:8788/api/v1/sandboxes/sb1/terminal";

    type Client = WebSocketStream<TcpStream>;

    /// Fake Sandport: echoes input as `in:<bytes>` and resize commands as `ctl:<json>`.
    async fn fake_terminal(headers: HeaderMap, ws: WebSocketUpgrade) -> Response {
        assert_eq!(headers[header::AUTHORIZATION], format!("Bearer {KEY}"));
        assert!(!headers.contains_key(header::COOKIE));
        assert!(!headers.contains_key(header::ORIGIN));
        assert!(!headers.contains_key(header::SEC_WEBSOCKET_PROTOCOL));
        ws.on_upgrade(|mut s| async move {
            // Like Sandport, end with a close frame when the shell exits.
            while let Some(Ok(msg)) = s.recv().await {
                let reply = match msg {
                    Message::Binary(b) => [b"in:".as_slice(), &b].concat(),
                    Message::Text(t) => format!("ctl:{}", t.as_str()).into_bytes(),
                    Message::Close(_) => break,
                    _ => continue,
                };
                if reply.ends_with(b"exit") {
                    break;
                }
                s.send(Message::Binary(reply.into())).await.unwrap();
            }
            let _ = s.send(Message::Close(None)).await;
        })
    }

    async fn start(ttl: Duration) -> (Arc<App>, std::net::SocketAddr) {
        let upstream = Router::new()
            .route("/v1/sandboxes/sb1/terminal", get(fake_terminal))
            .fallback(|| async { StatusCode::NOT_FOUND });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
        let vars = [
            ("SANDPORT_URL", url.as_str()),
            ("SANDPORT_KEY", KEY),
            ("DASHBOARD_PASSWORD", "correct horse battery staple"),
        ];
        let config = Config::from_vars(|k| {
            vars.iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| v.to_string())
        })
        .unwrap();
        let app = Arc::new(App::new(config, ttl));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let routes = router(app.clone());
        tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
        (app, addr)
    }

    async fn dial(
        addr: std::net::SocketAddr,
        url: &str,
        headers: &[(&str, &str)],
    ) -> Result<Client, tungstenite::Error> {
        let mut req = url.into_client_request().unwrap();
        for (k, v) in headers {
            let name = header::HeaderName::from_bytes(k.as_bytes()).unwrap();
            req.headers_mut().insert(name, v.parse().unwrap());
        }
        let tcp = TcpStream::connect(addr).await.unwrap();
        tokio_tungstenite::client_async(req, tcp)
            .await
            .map(|(ws, _)| ws)
    }

    fn status(r: Result<Client, tungstenite::Error>) -> u16 {
        match r {
            Err(tungstenite::Error::Http(res)) => res.status().as_u16(),
            Err(e) => panic!("unexpected error {e}"),
            Ok(_) => panic!("unexpected upgrade"),
        }
    }

    async fn next(ws: &mut Client) -> Up {
        timeout(Duration::from_secs(5), ws.next())
            .await
            .expect("message in time")
            .expect("open socket")
            .expect("valid message")
    }

    async fn closed_with(ws: &mut Client, code: u16) {
        match next(ws).await {
            Up::Close(Some(f)) => assert_eq!(f.code, CloseCode::from(code), "{f:?}"),
            other => panic!("expected close {code}, got {other:?}"),
        }
    }

    #[test]
    fn matches_only_the_exact_upgrade_route() {
        let req = |method: &str, uri: &str, upgrade: bool| {
            let mut b = Request::builder().method(method).uri(uri);
            if upgrade {
                b = b.header(header::UPGRADE, "WebSocket");
            }
            b.body(axum::body::Body::empty()).unwrap()
        };
        let ok = req("GET", "/api/v1/sandboxes/sb-1/terminal", true);
        assert_eq!(sandbox(&ok), Some("sb-1"));
        for (method, uri, upgrade) in [
            ("GET", "/api/v1/sandboxes/sb1/terminal", false),
            ("POST", "/api/v1/sandboxes/sb1/terminal", true),
            (
                "GET",
                "/api/v1/sandboxes/sb1/terminal?shell=/bin/bash",
                true,
            ),
            ("GET", "/api/v1/sandboxes/sb1/terminal?", true),
            ("GET", "/api/v1/sandboxes/sb1/terminal/", true),
            ("GET", "/api/v1/sandboxes/.x/terminal", true),
            ("GET", "/api/v1/sandboxes/a%2Fb/terminal", true),
            ("GET", "/api/v1/sandboxes//terminal", true),
            ("GET", "/api/v1/sandboxes/sb1/processes", true),
        ] {
            assert_eq!(sandbox(&req(method, uri, upgrade)), None, "{method} {uri}");
        }
    }

    #[test]
    fn validates_resize_commands() {
        assert_eq!(
            resize(r#"{"rows":40,"type":"resize","cols":100}"#).as_deref(),
            Some(r#"{"cols":100,"rows":40,"type":"resize"}"#)
        );
        for bad in [
            r#"{"type":"resize","cols":0,"rows":40}"#,
            r#"{"type":"resize","cols":100,"rows":1001}"#,
            r#"{"type":"resize","cols":100}"#,
            r#"{"type":"resize","cols":100,"rows":40,"shell":"/bin/bash"}"#,
            r#"{"type":"input","cols":100,"rows":40}"#,
            "ls -la\n",
        ] {
            assert_eq!(resize(bad), None, "{bad}");
        }
    }

    #[tokio::test]
    async fn bridges_input_output_and_resize_with_the_server_key() {
        let (app, addr) = start(Duration::from_secs(60)).await;
        let cookie = format!("sandport_dashboard={}", app.sessions.create());
        let mut ws = dial(
            addr,
            URL,
            &[
                ("origin", ORIGIN),
                ("cookie", &cookie),
                ("sec-websocket-protocol", PROTOCOL),
            ],
        )
        .await
        .unwrap();
        ws.send(Up::binary(b"ls\n".to_vec())).await.unwrap();
        assert_eq!(next(&mut ws).await, Up::binary(b"in:ls\n".to_vec()));
        ws.send(Up::text(r#"{"type":"resize","rows":40,"cols":100}"#))
            .await
            .unwrap();
        assert_eq!(
            next(&mut ws).await,
            Up::binary(br#"ctl:{"cols":100,"rows":40,"type":"resize"}"#.to_vec())
        );
        // Terminal input is binary only: text that is not a resize command closes the bridge.
        ws.send(Up::text("ls\n")).await.unwrap();
        closed_with(&mut ws, close_code::POLICY).await;
        assert_eq!(app.terminals.available_permits(), MAX_TERMINALS);
    }

    #[tokio::test]
    async fn upstream_exit_and_oversized_frames_close_the_bridge() {
        let (app, addr) = start(Duration::from_secs(60)).await;
        let cookie = format!("sandport_dashboard={}", app.sessions.create());
        let headers = [
            ("origin", ORIGIN),
            ("cookie", cookie.as_str()),
            ("sec-websocket-protocol", PROTOCOL),
        ];
        let mut ws = dial(addr, URL, &headers).await.unwrap();
        ws.send(Up::binary(b"exit".to_vec())).await.unwrap();
        closed_with(&mut ws, close_code::NORMAL).await;

        let mut ws = dial(addr, URL, &headers).await.unwrap();
        ws.send(Up::binary(vec![b'x'; MAX_MESSAGE + 1]))
            .await
            .unwrap();
        assert!(matches!(
            timeout(Duration::from_secs(5), ws.next()).await.unwrap(),
            Some(Ok(Up::Close(_))) | Some(Err(_)) | None
        ));
    }

    #[tokio::test]
    async fn logout_elsewhere_closes_the_terminal() {
        let (app, addr) = start(Duration::from_secs(60)).await;
        let token = app.sessions.create();
        let other = app.sessions.create();
        let cookie = format!("sandport_dashboard={token}");
        let headers = [
            ("origin", ORIGIN),
            ("cookie", cookie.as_str()),
            ("sec-websocket-protocol", PROTOCOL),
        ];
        let mut ws = dial(addr, URL, &headers).await.unwrap();
        // Another session signing out leaves this terminal open.
        app.sessions.remove(Some(&other));
        ws.send(Up::binary(b"pwd".to_vec())).await.unwrap();
        assert_eq!(next(&mut ws).await, Up::binary(b"in:pwd".to_vec()));
        app.sessions.remove(Some(&token));
        closed_with(&mut ws, close_code::POLICY).await;
        assert_eq!(status(dial(addr, URL, &headers).await), 401);
    }

    #[tokio::test]
    async fn session_expiry_closes_the_terminal() {
        let (app, addr) = start(Duration::from_millis(300)).await;
        let cookie = format!("sandport_dashboard={}", app.sessions.create());
        let mut ws = dial(
            addr,
            URL,
            &[
                ("origin", ORIGIN),
                ("cookie", &cookie),
                ("sec-websocket-protocol", PROTOCOL),
            ],
        )
        .await
        .unwrap();
        closed_with(&mut ws, close_code::POLICY).await;
    }

    #[tokio::test]
    async fn refuses_unsafe_handshakes() {
        let (app, addr) = start(Duration::from_secs(60)).await;
        let cookie = format!("sandport_dashboard={}", app.sessions.create());
        let good = [
            ("origin", ORIGIN),
            ("cookie", cookie.as_str()),
            ("sec-websocket-protocol", PROTOCOL),
        ];
        let without = |name: &str| -> Vec<(&str, &str)> {
            good.iter().copied().filter(|(k, _)| *k != name).collect()
        };
        let with = |name: &'static str, value: &'static str| -> Vec<(&str, &str)> {
            let mut h = without(name);
            h.push((name, value));
            h
        };
        let mut cross_site = good.to_vec();
        cross_site.push(("sec-fetch-site", "cross-site"));
        let cases = [
            (URL, without("origin"), 403),
            (URL, with("origin", "http://evil.example"), 403),
            (URL, with("origin", "null"), 403),
            (URL, cross_site, 403),
            (URL, without("cookie"), 401),
            (URL, with("cookie", "sandport_dashboard=00"), 401),
            (URL, without("sec-websocket-protocol"), 400),
            (URL, with("sec-websocket-protocol", "chat"), 400),
            (
                "ws://127.0.0.1:8788/api/v1/sandboxes/missing/terminal",
                good.to_vec(),
                404,
            ),
        ];
        for (url, headers, code) in cases {
            assert_eq!(status(dial(addr, url, &headers).await), code, "{headers:?}");
        }
        // Unexpected Host values fail before authentication.
        let evil = "ws://evil.example:8788/api/v1/sandboxes/sb1/terminal";
        assert_eq!(status(dial(addr, evil, &good).await), 421);
        // A query string is not the terminal route and keeps the regular API checks.
        let query = format!("{URL}?shell=/bin/bash");
        assert_eq!(status(dial(addr, &query, &good).await), 403);

        let held: Vec<_> = (0..MAX_TERMINALS)
            .map(|_| app.terminals.clone().try_acquire_owned().unwrap())
            .collect();
        assert_eq!(status(dial(addr, URL, &good).await), 503);
        drop(held);
        dial(addr, URL, &good).await.unwrap();
    }
}
