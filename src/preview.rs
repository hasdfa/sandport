use crate::{Config, Result, Sandbox, equal, err, header as field, id};
use axum::{
    body::Body,
    extract::Request,
    http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, Version, header},
    response::Response,
};
use axum_server::{accept::Accept, tls_rustls::RustlsAcceptor};
use chrono::Utc;
use hmac::{Hmac, Mac};
use hyper::{
    body::{Bytes, Frame, Incoming, SizeHint},
    upgrade::Upgraded,
};
use hyper_util::{
    client::legacy::{Client, connect::HttpConnector},
    rt::{TokioExecutor, TokioIo, TokioTimer},
    server::conn::auto::upgrade::downcast,
};
use regex::Regex;
use rustix::net::sockopt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::Sha256;
use std::{
    io::Cursor,
    net::SocketAddr,
    os::fd::AsFd,
    pin::{Pin, pin},
    sync::{Arc, LazyLock},
    task::{Context, Poll},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, copy, split},
    net::TcpStream,
    sync::{OwnedSemaphorePermit, Semaphore},
    time::timeout,
};
use url::form_urlencoded;

// One HTTP/2 connection can open 200 streams, so a large page load must fit or wait.
const MAX_STREAMS: usize = 256;
const SLOT_WAIT: Duration = Duration::from_secs(30);
const MAX_QUERY_TOKENS: usize = 4;
const LINGER: Duration = Duration::from_secs(5);
const PROBE_AFTER: Duration = Duration::from_secs(60);
const PROBE_EVERY: Duration = Duration::from_secs(30);
const PEER_LOST: Duration = Duration::from_secs(180);

/// Bounds the open requests and WebSockets of one sandbox, not of the whole server.
#[derive(Clone)]
pub struct Streams(Arc<Semaphore>);

impl Default for Streams {
    fn default() -> Self {
        Self(Arc::new(Semaphore::new(MAX_STREAMS)))
    }
}

impl Streams {
    pub async fn slot(&self) -> Result<OwnedSemaphorePermit> {
        match timeout(SLOT_WAIT, self.0.clone().acquire_owned()).await {
            Ok(Ok(slot)) => Ok(slot),
            _ => Err(err(
                429,
                "preview_busy",
                "Too many open preview connections for this sandbox",
            )),
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Exposure {
    pub port: u16,
    public: bool,
    direct: bool,
    protocol: String,
    ttl_seconds: u32,
}

impl Exposure {
    pub fn valid(&self) -> bool {
        self.port > 0
            && !self.public
            && !self.direct
            && matches!(self.protocol.as_str(), "" | "http")
            && self.ttl_seconds <= 31_536_000
    }
}

fn sign(key: &str, sandbox: &str, marker: &str, port: u16, expiry: i64, nonce: &str) -> String {
    let payload = format!("{port}.{expiry}.{nonce}");
    let mut mac =
        Hmac::<Sha256>::new_from_slice(key.as_bytes()).expect("HMAC accepts any key length");
    mac.update(format!("preview/{sandbox}/{marker}/{payload}").as_bytes());
    format!("{payload}.{}", hex::encode(mac.finalize().into_bytes()))
}

pub fn expose(config: &Config, b: &mut Sandbox, p: &Exposure) -> Value {
    let port = p.port;
    let marker = b.ports.entry(port).or_insert_with(id);
    let ttl = if p.ttl_seconds == 0 {
        86_400
    } else {
        i64::from(p.ttl_seconds)
    };
    let expiry = Utc::now().timestamp() + ttl;
    let token = sign(&config.key, &b.id, marker, port, expiry, &id());
    let url = format!("{}/preview/{}/{port}?t={token}", config.origin, b.id);
    json!({"port": port, "url": url, "token": token, "public": false, "protocol": "http"})
}

fn verify<'a>(config: &Config, b: &Sandbox, token: &'a str) -> Option<(u16, i64, &'a str)> {
    if token.len() > 120 {
        return None;
    }
    let mut fields = token.split('.');
    let port = fields.next()?.parse().ok()?;
    let expiry = fields.next()?.parse().ok()?;
    let nonce = fields.next()?;
    let marker = b.ports.get(&port)?;
    if marker.is_empty()
        || expiry <= Utc::now().timestamp()
        || nonce.is_empty()
        || b.revoked.contains_key(nonce)
    {
        return None;
    }
    let expected = sign(&config.key, &b.id, marker, port, expiry, nonce);
    equal(token, &expected).then_some((port, expiry, nonce))
}

pub fn authorized(config: &Config, b: &Sandbox, port: u16, req: &Request) -> bool {
    let valid = |token: &str| verify(config, b, token).is_some_and(|(signed, _, _)| signed == port);
    let query = req.uri().query().unwrap_or_default();
    form_urlencoded::parse(query.as_bytes())
        .filter(|(key, value)| key == "t" && TOKEN.is_match(value))
        .take(MAX_QUERY_TOKENS)
        .any(|(_, value)| valid(&value))
        || valid(field(req, "x-pt-token"))
        || valid(field(req, "x-pt-preview-token"))
}

pub fn revoke(config: &Config, b: &mut Sandbox, token: &str) -> Result<()> {
    let (_, expiry, nonce) = verify(config, b, token).ok_or_else(|| {
        err(
            400,
            "invalid_preview_token",
            "Expected a current preview token for this sandbox",
        )
    })?;
    let now = Utc::now().timestamp();
    b.revoked.retain(|_, until| *until > now);
    b.revoked.insert(nonce.to_owned(), expiry);
    Ok(())
}

static CLIENT: LazyLock<Client<HttpConnector, Body>> = LazyLock::new(|| {
    let mut connector = HttpConnector::new();
    connector.set_connect_timeout(Some(Duration::from_secs(5)));
    connector.set_keepalive(Some(PROBE_AFTER));
    connector.set_keepalive_interval(Some(PROBE_EVERY));
    connector.set_tcp_user_timeout(Some(PEER_LOST));
    Client::builder(TokioExecutor::new())
        .pool_timer(TokioTimer::new())
        .pool_idle_timeout(Duration::from_secs(30))
        .build(connector)
});

// Guest apps use `t` too, so only values that contain a token are ours.
static TOKEN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[0-9]+\.[0-9]+\.[^.]+\.[0-9a-f]{64}").unwrap());

fn target(uri: &Uri, ip: &str, port: u16) -> Option<Uri> {
    let address = SocketAddr::new(ip.parse().ok()?, port);
    let rest = uri.path().splitn(5, '/').nth(4).unwrap_or_default();
    let mut dest = format!("http://{address}/{rest}");
    let query = uri.query().unwrap_or_default().split('&').filter(|pair| {
        !form_urlencoded::parse(pair.as_bytes())
            .any(|(key, value)| key == "t" && TOKEN.is_match(&value))
    });
    let query = query.collect::<Vec<_>>().join("&");
    if !query.is_empty() {
        dest.push('?');
        dest.push_str(&query);
    }
    dest.parse().ok()
}

fn websocket(headers: &HeaderMap) -> bool {
    headers
        .get(header::UPGRADE)
        .is_some_and(|h| h.as_bytes().eq_ignore_ascii_case(b"websocket"))
        && headers
            .get_all(header::CONNECTION)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|v| v.split(','))
            .any(|v| v.trim().eq_ignore_ascii_case("upgrade"))
}

fn strip_hop_headers(headers: &mut HeaderMap, upgrade: bool) {
    let named: Vec<_> = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .filter_map(|value| value.trim().parse::<header::HeaderName>().ok())
        .collect();
    for name in named {
        headers.remove(name);
    }
    for name in [
        "connection",
        "keep-alive",
        "proxy-authenticate",
        "proxy-authorization",
        "proxy-connection",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
    ] {
        headers.remove(name);
    }
    if upgrade {
        headers.insert(header::CONNECTION, HeaderValue::from_static("upgrade"));
        headers.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
    }
}

fn strip_credentials(headers: &mut HeaderMap, key: &str) {
    for name in [
        "x-pt-token",
        "x-pt-preview-token",
        "referer",
        "host",
        "forwarded",
        "x-forwarded-host",
        "x-forwarded-proto",
        "x-forwarded-for",
    ] {
        headers.remove(name);
    }
    // The guest needs its own bearer token. Never pass the management key to it.
    if headers
        .get_all(header::AUTHORIZATION)
        .iter()
        .filter_map(|h| h.to_str().ok())
        .any(|value| {
            value.split_once(' ').is_some_and(|(scheme, token)| {
                scheme.eq_ignore_ascii_case("bearer") && equal(token.trim(), key)
            })
        })
    {
        headers.remove(header::AUTHORIZATION);
    }
}

// HTTP/2 clients split cookies into several fields. HTTP/1 guests expect one.
fn join_cookies(headers: &mut HeaderMap) {
    let cookies: Vec<_> = headers
        .get_all(header::COOKIE)
        .iter()
        .map(HeaderValue::as_bytes)
        .collect();
    if cookies.len() > 1
        && let Ok(joined) = HeaderValue::from_bytes(&cookies.join(&b"; "[..]))
    {
        headers.insert(header::COOKIE, joined);
    }
}

/// Keeps the sandbox's slot until the response body ends or the client leaves.
struct Held {
    body: Incoming,
    _slot: Option<OwnedSemaphorePermit>,
}

impl hyper::body::Body for Held {
    type Data = Bytes;
    type Error = hyper::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<hyper::Result<Frame<Bytes>>>> {
        Pin::new(&mut self.body).poll_frame(cx)
    }
    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }
    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

type TlsClient = <RustlsAcceptor as Accept<TcpStream, ()>>::Stream;

pub fn probe(socket: impl AsFd) -> rustix::io::Result<()> {
    sockopt::set_socket_keepalive(&socket, true)?;
    sockopt::set_tcp_keepidle(&socket, PROBE_AFTER)?;
    sockopt::set_tcp_keepintvl(&socket, PROBE_EVERY)
}

// A client that vanished sends no close, and would hold its slot until the guest ends.
fn detect_loss(client: &TcpStream) -> rustix::io::Result<()> {
    probe(client)?;
    sockopt::set_tcp_user_timeout(client, PEER_LOST.as_millis() as u32)
}

async fn relay_upgraded(guest: Upgraded, client: Upgraded) {
    let client = match downcast::<TokioIo<TcpStream>>(client) {
        Ok(parts) => {
            let client = parts.io.into_inner();
            let _ = detect_loss(&client);
            return relay(guest, client, parts.read_buf).await;
        }
        Err(client) => client,
    };
    match downcast::<TokioIo<TlsClient>>(client) {
        Ok(parts) => {
            let client = parts.io.into_inner();
            let _ = detect_loss(client.get_ref().0);
            relay(guest, client, parts.read_buf).await;
        }
        Err(client) => relay(guest, TokioIo::new(client), Bytes::new()).await,
    }
}

async fn relay(guest: Upgraded, client: impl AsyncRead + AsyncWrite, early: Bytes) {
    let (mut guest_read, mut guest_write) = split(TokioIo::new(guest));
    let (client_read, mut client_write) = split(client);
    let mut client_read = Cursor::new(early).chain(client_read);
    let mut up = pin!(async {
        let _ = copy(&mut client_read, &mut guest_write).await;
        let _ = guest_write.shutdown().await;
    });
    let mut down = pin!(async {
        let _ = copy(&mut guest_read, &mut client_write).await;
        let _ = client_write.shutdown().await;
    });
    // A guest can ignore the client's close, so the other direction gets limited time.
    tokio::select! {
        () = &mut up => drop(timeout(LINGER, down).await),
        () = &mut down => drop(timeout(LINGER, up).await),
    }
}

pub async fn forward(
    config: &Config,
    ip: &str,
    port: u16,
    mut req: Request,
    slot: OwnedSemaphorePermit,
) -> Result<Response> {
    let unavailable = || err(502, "unavailable", "Preview upstream unreachable");
    if req.method() == Method::CONNECT {
        return Err(err(501, "unsupported", "Raw TCP previews are unavailable"));
    }
    *req.uri_mut() = target(req.uri(), ip, port).ok_or_else(unavailable)?;
    // The client refuses to send an HTTP/2 request to an HTTP/1 guest.
    *req.version_mut() = Version::HTTP_11;
    join_cookies(req.headers_mut());
    let upgrade = req.method() == Method::GET && websocket(req.headers());
    let downstream = upgrade.then(|| hyper::upgrade::on(&mut req));
    strip_hop_headers(req.headers_mut(), upgrade);
    strip_credentials(req.headers_mut(), &config.key);
    let mut response = timeout(Duration::from_secs(120), CLIENT.request(req))
        .await
        .map_err(|_| unavailable())?
        .map_err(|_| unavailable())?;
    let switching = response.status() == StatusCode::SWITCHING_PROTOCOLS;
    let slot = if switching {
        let downstream = downstream
            .filter(|_| websocket(response.headers()))
            .ok_or_else(unavailable)?;
        let upstream = hyper::upgrade::on(&mut response);
        tokio::spawn(async move {
            if let Ok((guest, client)) = tokio::try_join!(upstream, downstream) {
                relay_upgraded(guest, client).await;
            }
            drop(slot);
        });
        None
    } else {
        Some(slot)
    };
    let headers = response.headers_mut();
    strip_hop_headers(headers, switching);
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response.map(|body| Body::new(Held { body, _slot: slot })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, extract::State};
    use tokio::net::TcpListener;

    #[test]
    fn private_http_only() {
        let exposure = |data| serde_json::from_value::<Exposure>(data).unwrap().valid();
        assert!(exposure(json!({"port": 8000, "ttl_seconds": 86400})));
        assert!(!exposure(json!({"port": 8000, "public": true})));
        assert!(!exposure(json!({"port": 8000, "protocol": "tcp"})));
        assert!(!exposure(json!({"port": 8000, "ttl_seconds": 31536001})));
        assert_eq!(
            sign(
                "test-key",
                "sbx_demo",
                "marker",
                8000,
                2_000_000_000,
                "nonce"
            ),
            "8000.2000000000.nonce.2e759fac8d1d393c1a30f6c4bab120b1997ea51a6ee93c1577bafb596e673672"
        );
    }

    #[test]
    fn remove_all_tokens_and_preserve_guest_path() {
        let token = sign("key", "sbx_demo", "marker", 8000, 2_000_000_000, "nonce");
        let uri = format!("/preview/sbx_demo/8000/a%2Fb?t={token}&z=3&%74={token}")
            .parse()
            .unwrap();
        assert_eq!(
            target(&uri, "127.0.0.1", 8000).unwrap(),
            "http://127.0.0.1:8000/a%2Fb?z=3"
        );
        let root = format!("/preview/sbx_demo/8000?t={token}").parse().unwrap();
        assert_eq!(target(&root, "::1", 8000).unwrap(), "http://[::1]:8000/");
    }

    #[test]
    fn headers_keep_guest_authorization_and_websocket_upgrade() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "connection",
            "keep-alive, Upgrade, x-other".parse().unwrap(),
        );
        headers.insert("upgrade", "WebSocket".parse().unwrap());
        headers.insert("x-other", "private".parse().unwrap());
        headers.insert("x-pt-token", "secret".parse().unwrap());
        headers.insert("authorization", "Bearer agent".parse().unwrap());
        assert!(websocket(&headers));
        strip_hop_headers(&mut headers, true);
        strip_credentials(&mut headers, "api-key");
        assert_eq!(headers["authorization"], "Bearer agent");
        assert!(!headers.contains_key("x-pt-token"));
        assert!(!headers.contains_key("x-other"));
        assert!(websocket(&headers));
        headers.append("authorization", "Bearer api-key".parse().unwrap());
        strip_credentials(&mut headers, "api-key");
        assert!(!headers.contains_key("authorization"));
    }

    #[test]
    fn guest_query_reaches_the_guest_unchanged() {
        // Vite adds `t` to hot updates and matches bare `url` and `raw` flags.
        let uri = "/preview/sbx_demo/8000/logo.svg?import&url&t=1766880000000&q=a%20b"
            .parse()
            .unwrap();
        assert_eq!(
            target(&uri, "127.0.0.1", 8000).unwrap(),
            "http://127.0.0.1:8000/logo.svg?import&url&t=1766880000000&q=a%20b"
        );
    }

    #[test]
    fn guest_query_does_not_hide_a_header_token() {
        let config = Config::test(tempfile::tempdir().unwrap().path().to_owned());
        let mut b = Sandbox::default();
        let exposed = expose(
            &config,
            &mut b,
            &Exposure {
                port: 8000,
                ..Default::default()
            },
        );
        let token = exposed["token"].as_str().unwrap();
        let allowed = |query: &str, header: &str| {
            let req = Request::get(format!("/preview/sbx/8000/?{query}"))
                .header("x-pt-preview-token", header)
                .body(Body::empty())
                .unwrap();
            authorized(&config, &b, 8000, &req)
        };
        assert!(allowed("", token));
        assert!(allowed("t=1766880000000", token));
        assert!(allowed(&format!("t={token}&t=1766880000000"), ""));
        assert!(!allowed("t=1766880000000", ""));
        assert!(!allowed("", ""));
    }

    async fn proxy(guest: SocketAddr) -> SocketAddr {
        let config = Config::test(tempfile::tempdir().unwrap().path().to_owned());
        let streams = Streams::default();
        let app = Router::new().fallback(move |req| {
            let (config, streams) = (config.clone(), streams.clone());
            async move {
                let slot = streams.slot().await?;
                forward(&config, "127.0.0.1", guest.port(), req, slot).await
            }
        });
        let listener = crate::listen(([127, 0, 0, 1], 0).into()).unwrap();
        let address = listener.local_addr().unwrap();
        let server = axum_server::from_tcp(listener).unwrap();
        tokio::spawn(server.serve(app.into_make_service()));
        address
    }

    async fn head(stream: &mut TcpStream) -> String {
        let mut data = Vec::new();
        while !data.ends_with(b"\r\n\r\n") {
            data.push(stream.read_u8().await.unwrap());
        }
        String::from_utf8(data).unwrap()
    }

    // A closed socket disappears or loses its inode, even while the peer keeps its end open.
    fn open_socket(local: SocketAddr, remote: SocketAddr) -> bool {
        socket_timer(local, remote).is_some()
    }

    fn socket_timer(local: SocketAddr, remote: SocketAddr) -> Option<String> {
        let ends = [local, remote].map(|a| format!(":{:04X}", a.port()));
        let table = std::fs::read_to_string("/proc/self/net/tcp").unwrap();
        table.lines().skip(1).find_map(|line| {
            let row: Vec<_> = line.split_whitespace().collect();
            (row[1].ends_with(&ends[0]) && row[2].ends_with(&ends[1]) && row[9] != "0")
                .then(|| row[5].to_owned())
        })
    }

    #[tokio::test]
    async fn guest_cannot_keep_a_websocket_open_after_the_client_leaves() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let guest = listener.local_addr().unwrap();
        let mut client = TcpStream::connect(proxy(guest).await).await.unwrap();
        let request = "GET /preview/sbx/1/ HTTP/1.1\r\nhost: x\r\nconnection: upgrade\r\nupgrade: websocket\r\n\r\n";
        client.write_all(request.as_bytes()).await.unwrap();
        let (mut upstream, relay) = listener.accept().await.unwrap();
        head(&mut upstream).await;
        let accept =
            b"HTTP/1.1 101 Switching Protocols\r\nconnection: upgrade\r\nupgrade: websocket\r\n\r\n";
        upstream.write_all(accept).await.unwrap();
        assert!(head(&mut client).await.starts_with("HTTP/1.1 101"));
        client.write_all(b"ping").await.unwrap();
        let mut ping = [0; 4];
        upstream.read_exact(&mut ping).await.unwrap();
        upstream.write_all(b"pong").await.unwrap();
        client.read_exact(&mut ping).await.unwrap();
        assert_eq!(&ping, b"pong");
        assert!(open_socket(relay, guest));

        drop(client);
        assert_eq!(upstream.read(&mut ping).await.unwrap(), 0);
        for _ in 0..80 {
            if !open_socket(relay, guest) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("the guest still holds the relay");
    }

    #[tokio::test]
    async fn http2_request_reaches_an_http1_guest() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = proxy(listener.local_addr().unwrap()).await;
        let guest = tokio::spawn(async move {
            let (mut upstream, _) = listener.accept().await.unwrap();
            let request = head(&mut upstream).await;
            let reply = b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok";
            upstream.write_all(reply).await.unwrap();
            request
        });
        let stream = TokioIo::new(TcpStream::connect(address).await.unwrap());
        let (mut sender, connection) =
            hyper::client::conn::http2::handshake(TokioExecutor::new(), stream)
                .await
                .unwrap();
        tokio::spawn(connection);
        let request = Request::get("http://localhost/preview/sbx/1/page")
            .header("cookie", "a=1")
            .header("cookie", "b=2")
            .body(Body::empty())
            .unwrap();
        let response = sender.send_request(request).await.unwrap();
        assert_eq!(response.status(), 200);
        let request = guest.await.unwrap();
        assert!(request.starts_with("GET /page HTTP/1.1\r\n"), "{request}");
        assert!(request.contains("\r\ncookie: a=1; b=2\r\n"), "{request}");
    }

    #[tokio::test]
    async fn one_sandbox_cannot_hold_unlimited_streams() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        // Connections pile up before the first accept, and musl builds queue only 128.
        rustix::net::listen(&listener, 1024).unwrap();
        let address = proxy(listener.local_addr().unwrap()).await;
        let mut clients = Vec::new();
        for _ in 0..=MAX_STREAMS {
            let mut client = TcpStream::connect(address).await.unwrap();
            let request = b"GET /preview/sbx/1/ HTTP/1.1\r\nhost: x\r\n\r\n";
            client.write_all(request).await.unwrap();
            clients.push(client);
        }
        let mut held = Vec::new();
        while let Ok(guest) = timeout(Duration::from_secs(1), listener.accept()).await {
            let (mut stream, _) = guest.unwrap();
            head(&mut stream).await;
            let reply = b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n";
            stream.write_all(reply).await.unwrap();
            held.push(stream);
        }
        assert_eq!(held.len(), MAX_STREAMS);
        // The freed slot goes to the request that was already waiting.
        clients.remove(0);
        timeout(Duration::from_secs(5), listener.accept())
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn full_sandbox_queues_a_request_then_refuses_it() {
        let streams = Streams::default();
        let mut held = Vec::new();
        for _ in 0..MAX_STREAMS {
            held.push(streams.slot().await.unwrap());
        }
        let busy = streams.slot().await.unwrap_err();
        assert_eq!((busy.status, busy.code), (429, "preview_busy"));
        let free = async {
            tokio::time::sleep(Duration::from_secs(29)).await;
            held.pop();
        };
        let ((), slot) = tokio::join!(free, streams.slot());
        assert!(slot.is_ok());
    }

    #[tokio::test]
    async fn relay_probes_both_peers_and_keeps_early_data() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let guest = listener.local_addr().unwrap();
        let address = proxy(guest).await;
        let mut client = TcpStream::connect(address).await.unwrap();
        let request = "GET /preview/sbx/1/ HTTP/1.1\r\nhost: x\r\nconnection: upgrade\r\nupgrade: websocket\r\n\r\nearly";
        client.write_all(request.as_bytes()).await.unwrap();
        let (mut upstream, relay) = listener.accept().await.unwrap();
        head(&mut upstream).await;
        let accept =
            b"HTTP/1.1 101 Switching Protocols\r\nconnection: upgrade\r\nupgrade: websocket\r\n\r\n";
        upstream.write_all(accept).await.unwrap();
        head(&mut client).await;
        let mut early = [0; 5];
        upstream.read_exact(&mut early).await.unwrap();
        assert_eq!(&early, b"early");
        // Timer 02 is keepalive. It stays off unless the socket asks for it.
        for (local, remote) in [(relay, guest), (address, client.local_addr().unwrap())] {
            let mut timer = String::new();
            for _ in 0..30 {
                timer = socket_timer(local, remote).unwrap();
                if timer.starts_with("02:") {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            assert!(timer.starts_with("02:"), "{local} to {remote}: {timer}");
        }
    }

    #[test]
    fn token_with_extra_text_never_reaches_the_guest() {
        let token = sign("key", "sbx_demo", "marker", 8000, 2_000_000_000, &id());
        for value in ["{}x", "{}%20", "{};a=1", "x{}", "%20{}"] {
            let value = value.replace("{}", &token);
            let uri = format!("/preview/sbx_demo/8000/?t={value}&t=17&z=3")
                .parse()
                .unwrap();
            assert_eq!(
                target(&uri, "127.0.0.1", 8000).unwrap(),
                "http://127.0.0.1:8000/?t=17&z=3"
            );
        }
    }

    #[test]
    fn only_a_few_query_tokens_are_checked() {
        let config = Config::test(tempfile::tempdir().unwrap().path().to_owned());
        let mut b = Sandbox::default();
        let mut token = || {
            let port = Exposure {
                port: 8000,
                ..Default::default()
            };
            expose(&config, &mut b, &port)["token"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        let (valid, other) = (token(), token());
        let forged = format!(
            "t={}{}&",
            &valid[..valid.len() - 64],
            &other[other.len() - 64..]
        );
        let allowed = |decoys: String| {
            let uri = format!("/preview/sbx/8000/?{decoys}t={valid}");
            let req = Request::get(uri).body(Body::empty()).unwrap();
            authorized(&config, &b, 8000, &req)
        };
        assert!(allowed("t=17&".repeat(50)));
        assert!(allowed(forged.repeat(MAX_QUERY_TOKENS - 1)));
        assert!(!allowed(forged.repeat(MAX_QUERY_TOKENS)));
    }

    #[tokio::test(start_paused = true)]
    async fn token_is_checked_again_after_waiting_for_a_slot() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::test(dir.path().to_owned());
        let mut b = Sandbox::default();
        b.id = "sbx_demo".into();
        // Without the second check, this state ends in 409 before any backend call.
        b.state = "deleting".into();
        let port = Exposure {
            port: 8000,
            ..Default::default()
        };
        let exposed = expose(&config, &mut b, &port);
        let slots = b.previews.0.clone();
        let held = slots.acquire_many_owned(MAX_STREAMS as u32).await.unwrap();
        let app = crate::App::test(config).await;
        app.boxes.lock().await.insert(b.id.clone(), b);
        let req = Request::get("/preview/sbx_demo/8000/")
            .header("x-pt-token", exposed["token"].as_str().unwrap())
            .body(Body::empty())
            .unwrap();
        let waiting = tokio::spawn(crate::api::route(State(app.clone()), req));
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(!waiting.is_finished());
        app.boxes
            .lock()
            .await
            .get_mut("sbx_demo")
            .unwrap()
            .ports
            .clear();
        drop(held);
        assert_eq!(waiting.await.unwrap().status(), 403);
    }
}
