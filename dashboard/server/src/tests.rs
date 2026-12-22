use crate::{App, auth, config::Config, proxy, router};
use axum::{
    Router,
    body::{Body, Bytes, to_bytes},
    extract::Request,
    http::{HeaderMap, Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};
use tower::ServiceExt;

const HOST: &str = "127.0.0.1:8788";
const ORIGIN: &str = "http://127.0.0.1:8788";
const PASSWORD: &str = "correct horse battery staple";
const KEY: &str = "server-side-key";

#[derive(Clone, Debug)]
struct Seen {
    method: Method,
    uri: String,
    headers: HeaderMap,
    body: Bytes,
}

type Log = Arc<Mutex<Vec<Seen>>>;
type Tweak = Box<dyn FnOnce(&mut HeaderMap)>;

async fn fake_sandport(req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let body = to_bytes(body, 1 << 20).await.unwrap();
    let log = parts.extensions.get::<Log>().unwrap().clone();
    log.lock().unwrap().push(Seen {
        method: parts.method.clone(),
        uri: parts.uri.to_string(),
        headers: parts.headers.clone(),
        body: body.clone(),
    });
    if parts
        .headers
        .get(header::AUTHORIZATION)
        .map(|v| v.as_bytes())
        != Some(format!("Bearer {KEY}").as_bytes())
    {
        return (
            StatusCode::UNAUTHORIZED,
            axum::Json(json!({"code":"unauthorized","error":"no"})),
        )
            .into_response();
    }
    let json = |status: u16, v: Value| {
        (StatusCode::from_u16(status).unwrap(), axum::Json(v)).into_response()
    };
    match (parts.method.as_str(), parts.uri.path()) {
        ("GET", "/v1/sandboxes") => json(200, json!([{"id":"sb1","state":"running"}])),
        ("POST", "/v1/sandboxes") => {
            let v: Value = serde_json::from_slice(&body).unwrap();
            json(201, json!({"id":"sb2","echo":v}))
        }
        ("POST", "/v1/sandboxes/sb1/stop") => json(200, json!({"id":"sb1","state":"stopped"})),
        ("GET", "/v1/sandboxes/sb1/files") => (
            [
                (header::CONTENT_TYPE.as_str(), "text/html"),
                ("set-cookie", "upstream=1"),
                ("etag", "\"v1\""),
                ("x-total-bytes", "25"),
                ("x-secret", "leak"),
            ],
            "<script>alert(1)</script>",
        )
            .into_response(),
        ("GET", "/v1/sandboxes/sb2/files") => {
            ([("x-pt-eof", "true"), ("x-total-bytes", "5")], "hello").into_response()
        }
        ("PUT", "/v1/sandboxes/sb2/files/atomic") => {
            json(200, json!({"ok":true,"size":body.len()}))
        }
        ("GET", "/v1/volumes/v/files/stat") => json(
            200,
            json!({
                "mode": 0o640, "version": "a".repeat(64), "size": 1
            }),
        ),
        ("PUT", "/v1/volumes/v/files/content") => json(
            201,
            json!({
                "version": "b".repeat(64), "size":body.len()
            }),
        ),
        ("GET", "/v1/volumes/big/files/content") => (
            [(header::CONTENT_TYPE, "application/octet-stream")],
            vec![b'x'; 2 << 20],
        )
            .into_response(),
        ("GET", "/v1/regions") => json(401, json!({"code":"unauthorized","error":"bad key"})),
        ("GET", "/v1/runtimes") => (
            StatusCode::FOUND,
            [(header::LOCATION, "http://evil.example/")],
        )
            .into_response(),
        ("GET", "/v1/diagnostics") => "plain text".into_response(),
        ("GET", "/v1/templates/missing") => json(
            404,
            json!({"code":"not_found","error":"Template not found"}),
        ),
        ("DELETE", "/v1/sandboxes/sb1") => json(200, json!({"id":"sb1","state":"deleted"})),
        _ => json(
            418,
            json!({"code":"unexpected","error":parts.uri.to_string()}),
        ),
    }
}

struct Harness {
    app: Router,
    log: Log,
    _dist: tempfile::TempDir,
}

fn vars(extra: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
    let mut map: HashMap<String, String> =
        [("SANDPORT_KEY", KEY), ("DASHBOARD_PASSWORD", PASSWORD)]
            .iter()
            .chain(extra)
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
    map.retain(|_, v| !v.is_empty());
    move |k| map.get(k).cloned()
}

async fn harness_with(ttl: Duration) -> Harness {
    let log: Log = Log::default();
    let upstream = Router::new()
        .fallback(fake_sandport)
        .layer(axum::Extension(log.clone()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });

    let dist = tempfile::tempdir().unwrap();
    std::fs::write(
        dist.path().join("index.html"),
        "<!doctype html><div id=root>",
    )
    .unwrap();
    std::fs::create_dir(dist.path().join("assets")).unwrap();
    std::fs::write(dist.path().join("assets/index-abc123.js"), "console.log(1)").unwrap();
    std::fs::write(dist.path().join("favicon.svg"), "<svg/>").unwrap();
    std::os::unix::fs::symlink("/etc/hostname", dist.path().join("assets/link.js")).unwrap();

    let url = format!("http://127.0.0.1:{port}/");
    let config = Config::from_vars(vars(&[
        ("SANDPORT_URL", &url),
        ("DASHBOARD_DIST", dist.path().to_str().unwrap()),
    ]))
    .unwrap();
    Harness {
        app: router(Arc::new(App::new(config, ttl))),
        log,
        _dist: dist,
    }
}

async fn harness() -> Harness {
    harness_with(auth::SESSION_TTL).await
}

struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    body: Bytes,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap()
    }
    fn code(&self) -> String {
        self.json()["code"].as_str().unwrap_or_default().into()
    }
}

impl Harness {
    /// Sends a well-formed same-origin dashboard request, then applies `tweak`.
    async fn send(
        &self,
        method: &str,
        path: &str,
        body: Option<&str>,
        cookie: Option<&str>,
        tweak: impl FnOnce(&mut HeaderMap),
    ) -> Reply {
        let mut req = Request::builder()
            .method(method)
            .uri(path)
            .body(Body::from(body.unwrap_or_default().to_owned()))
            .unwrap();
        let h = req.headers_mut();
        h.insert(header::HOST, HOST.parse().unwrap());
        if path.starts_with("/api") {
            h.insert("x-sandport-dashboard", "1".parse().unwrap());
            h.insert("sec-fetch-site", "same-origin".parse().unwrap());
            if method != "GET" {
                h.insert(header::ORIGIN, ORIGIN.parse().unwrap());
            }
        }
        if body.is_some() {
            h.insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
        }
        if let Some(c) = cookie {
            h.insert(header::COOKIE, c.parse().unwrap());
        }
        tweak(h);
        let res = self.app.clone().oneshot(req).await.unwrap();
        let (parts, body) = res.into_parts();
        Reply {
            status: parts.status,
            headers: parts.headers,
            body: to_bytes(body, 4 << 20).await.unwrap(),
        }
    }

    async fn api(
        &self,
        method: &str,
        path: &str,
        body: Option<&str>,
        cookie: Option<&str>,
    ) -> Reply {
        self.send(method, path, body, cookie, |_| {}).await
    }

    async fn login(&self) -> String {
        let r = self
            .api(
                "POST",
                "/api/login",
                Some(&json!({"password":PASSWORD}).to_string()),
                None,
            )
            .await;
        assert_eq!(r.status, StatusCode::OK);
        let set = r.headers[header::SET_COOKIE].to_str().unwrap();
        set.split(';').next().unwrap().to_string()
    }

    fn seen(&self) -> Vec<Seen> {
        self.log.lock().unwrap().clone()
    }
}

#[test]
fn config_defaults_and_validation() {
    let c = Config::from_vars(vars(&[])).unwrap();
    assert_eq!(c.upstream, "http://127.0.0.1:8787");
    assert_eq!(c.listen.to_string(), "127.0.0.1:8788");
    assert_eq!(c.dist.to_str(), Some("../dist"));
    assert_eq!(
        c.origins,
        ["http://127.0.0.1:8788", "http://localhost:8788"]
    );
    assert!(!c.secure);

    let c = Config::from_vars(vars(&[
        ("DASHBOARD_ORIGIN", "HTTPS://Dash.Example.com:443/"),
        ("DASHBOARD_LISTEN", "0.0.0.0:9000"),
        ("SANDPORT_URL", "https://sandport.internal/base/"),
    ]))
    .unwrap();
    assert_eq!(c.origins, ["https://dash.example.com"]);
    assert_eq!(c.hosts, ["dash.example.com", "0.0.0.0:9000"]);
    assert_eq!(c.upstream, "https://sandport.internal/base");
    assert!(c.secure);
    let secure = auth::set_cookie(true, Some("t"), Duration::from_secs(5));
    assert!(secure.starts_with("__Host-sandport_dashboard=t;") && secure.ends_with("; Secure"));
    assert!(secure.contains("Path=/;"));

    for bad in [
        vec![("DASHBOARD_PASSWORD", "")],
        vec![("DASHBOARD_PASSWORD", "short-pass")],
        vec![("DASHBOARD_PASSWORD", "aaaaaaaaaaaaaaaaaaaaaaaa")],
        vec![("SANDPORT_KEY", PASSWORD)],
        vec![("SANDPORT_KEY", "")],
        vec![("DASHBOARD_LISTEN", "0.0.0.0:8788")],
        vec![("DASHBOARD_LISTEN", "localhost")],
        vec![("SANDPORT_URL", "ftp://host")],
        vec![("SANDPORT_URL", "http://user:pw@host")],
        vec![("SANDPORT_URL", "http://host/?x=1")],
        vec![("SANDPORT_URL", "/relative")],
        vec![("DASHBOARD_ORIGIN", "https://dash.example.com/path")],
        vec![("DASHBOARD_ORIGIN", "javascript://x")],
    ] {
        assert!(Config::from_vars(vars(&bad)).is_err(), "{bad:?} accepted");
    }
}

#[tokio::test]
async fn login_session_logout() {
    let h = harness().await;
    let r = h.api("GET", "/api/session", None, None).await;
    assert_eq!(r.json(), json!({"authenticated":false}));
    assert_eq!(r.headers[header::CACHE_CONTROL], "no-store");

    let r = h
        .api(
            "POST",
            "/api/login",
            Some(r#"{"password":"wrong password 123456"}"#),
            None,
        )
        .await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (StatusCode::UNAUTHORIZED, "invalid_password")
    );
    assert!(r.headers.get(header::SET_COOKIE).is_none());

    let r = h
        .api(
            "POST",
            "/api/login",
            Some(&json!({"password":PASSWORD}).to_string()),
            None,
        )
        .await;
    assert_eq!(r.json(), json!({"authenticated":true}));
    let set = r.headers[header::SET_COOKIE].to_str().unwrap().to_string();
    for attr in ["HttpOnly", "SameSite=Strict", "Path=/api;", "Max-Age=43200"] {
        assert!(set.contains(attr), "{set}");
    }
    assert!(!set.contains("Secure"));
    let cookie = set.split(';').next().unwrap().to_string();
    assert_eq!(cookie.len(), "sandport_dashboard=".len() + 64);

    let r = h.api("GET", "/api/session", None, Some(&cookie)).await;
    assert_eq!(r.json(), json!({"authenticated":true}));

    let r = h.api("POST", "/api/logout", None, Some(&cookie)).await;
    assert_eq!(r.json(), json!({"authenticated":false}));
    assert!(
        r.headers[header::SET_COOKIE]
            .to_str()
            .unwrap()
            .contains("Max-Age=0")
    );
    let r = h.api("GET", "/api/session", None, Some(&cookie)).await;
    assert_eq!(r.json(), json!({"authenticated":false}));
    let r = h.api("GET", "/api/v1/sandboxes", None, Some(&cookie)).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);

    // Login bodies must be JSON with only the password field.
    let r = h
        .send("POST", "/api/login", Some(PASSWORD), None, |m| {
            m.insert(header::CONTENT_TYPE, "text/plain".parse().unwrap());
        })
        .await;
    assert_eq!(r.status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    let r = h
        .api(
            "POST",
            "/api/login",
            Some(r#"{"password":"x","extra":1}"#),
            None,
        )
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let r = h.api("GET", "/api/login", None, None).await;
    assert_eq!(r.status, StatusCode::METHOD_NOT_ALLOWED);
    assert!(h.seen().is_empty());
}

#[tokio::test]
async fn sessions_expire_and_are_bounded() {
    let h = harness_with(Duration::ZERO).await;
    let cookie = h.login().await;
    let r = h.api("GET", "/api/session", None, Some(&cookie)).await;
    assert_eq!(r.json(), json!({"authenticated":false}));

    let s = auth::Sessions::new(Duration::from_secs(60));
    let first = s.create();
    for _ in 0..auth::MAX_SESSIONS {
        s.create();
    }
    assert!(!s.valid(Some(&first)));
    let last = s.create();
    assert!(s.valid(Some(&last)));
}

#[tokio::test]
async fn failed_logins_are_throttled() {
    let h = harness().await;
    for _ in 0..auth::MAX_FAILURES {
        h.api("POST", "/api/login", Some(r#"{"password":"nope"}"#), None)
            .await;
    }
    let r = h
        .api(
            "POST",
            "/api/login",
            Some(&json!({"password":PASSWORD}).to_string()),
            None,
        )
        .await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (StatusCode::TOO_MANY_REQUESTS, "login_throttled")
    );
}

#[tokio::test]
async fn csrf_and_host_checks() {
    let h = harness().await;
    let cookie = h.login().await;
    let login = json!({"password":PASSWORD}).to_string();
    let cases: Vec<(&str, &str, Tweak, u16)> = vec![
        (
            "GET",
            "/api/session",
            Box::new(|m| drop(m.remove("x-sandport-dashboard"))),
            403,
        ),
        (
            "GET",
            "/api/session",
            Box::new(|m| drop(m.insert("x-sandport-dashboard", "true".parse().unwrap()))),
            403,
        ),
        (
            "POST",
            "/api/login",
            Box::new(|m| drop(m.remove("x-sandport-dashboard"))),
            403,
        ),
        (
            "POST",
            "/api/logout",
            Box::new(|m| drop(m.remove(header::ORIGIN))),
            403,
        ),
        (
            "POST",
            "/api/login",
            Box::new(|m| drop(m.insert(header::ORIGIN, "http://evil.example".parse().unwrap()))),
            403,
        ),
        (
            "GET",
            "/api/v1/sandboxes",
            Box::new(|m| drop(m.insert(header::ORIGIN, "null".parse().unwrap()))),
            403,
        ),
        (
            "GET",
            "/api/v1/sandboxes",
            Box::new(|m| drop(m.insert("sec-fetch-site", "cross-site".parse().unwrap()))),
            403,
        ),
        (
            "GET",
            "/api/v1/sandboxes",
            Box::new(|m| drop(m.insert(header::HOST, "evil.example:8788".parse().unwrap()))),
            421,
        ),
        (
            "GET",
            "/",
            Box::new(|m| drop(m.insert(header::HOST, "rebind.example:8788".parse().unwrap()))),
            421,
        ),
    ];
    for (method, path, tweak, status) in cases {
        let body = (path == "/api/login").then_some(login.as_str());
        let r = h.send(method, path, body, Some(&cookie), tweak).await;
        assert_eq!(r.status.as_u16(), status, "{method} {path}");
    }
    // A logout without the header must not end the session.
    let r = h.api("GET", "/api/session", None, Some(&cookie)).await;
    assert_eq!(r.json(), json!({"authenticated":true}));
    // localhost is an accepted alias for a loopback listener.
    let r = h
        .send("POST", "/api/logout", None, Some(&cookie), |m| {
            m.insert(header::HOST, "localhost:8788".parse().unwrap());
            m.insert(header::ORIGIN, "http://localhost:8788".parse().unwrap());
        })
        .await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(h.seen().is_empty());
}

#[tokio::test]
async fn proxies_allowlisted_requests_with_server_key_only() {
    let h = harness().await;
    let cookie = h.login().await;
    let r = h
        .send(
            "GET",
            "/api/v1/sandboxes?limit=5&offset=0&paginated=true",
            None,
            Some(&cookie),
            |m| {
                m.insert(
                    header::AUTHORIZATION,
                    "Bearer browser-supplied".parse().unwrap(),
                );
                m.insert("x-forwarded-for", "1.2.3.4".parse().unwrap());
                m.insert("idempotency-key", "not-for-get".parse().unwrap());
            },
        )
        .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.json(), json!([{"id":"sb1","state":"running"}]));
    assert_eq!(r.headers[header::CONTENT_TYPE], "application/json");
    assert_eq!(r.headers[header::CACHE_CONTROL], "no-store");

    let seen = h.seen();
    let req = &seen[0];
    assert_eq!(req.uri, "/v1/sandboxes?limit=5&offset=0&paginated=true");
    assert_eq!(
        req.headers[header::AUTHORIZATION],
        format!("Bearer {KEY}").as_str()
    );
    for name in [
        "cookie",
        "origin",
        "x-sandport-dashboard",
        "sec-fetch-site",
        "x-forwarded-for",
        "idempotency-key",
    ] {
        assert!(!req.headers.contains_key(name), "forwarded {name}");
    }

    let r = h
        .send(
            "POST",
            "/api/v1/sandboxes",
            Some(r#"{"ttl_seconds":900}"#),
            Some(&cookie),
            |m| {
                m.insert("idempotency-key", "dashboard-test".parse().unwrap());
            },
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED);
    assert_eq!(r.json()["echo"], json!({"ttl_seconds":900}));
    let req = &h.seen()[1];
    assert_eq!(req.headers[header::CONTENT_TYPE], "application/json");
    assert_eq!(req.headers["idempotency-key"], "dashboard-test");
    assert_eq!(req.body.as_ref(), br#"{"ttl_seconds":900}"#);

    let r = h
        .api("POST", "/api/v1/sandboxes/sb1/stop", None, Some(&cookie))
        .await;
    assert_eq!(r.json()["state"], "stopped");
    assert!(!h.seen()[2].headers.contains_key(header::CONTENT_TYPE));
    let r = h
        .api("DELETE", "/api/v1/sandboxes/sb1", None, Some(&cookie))
        .await;
    assert_eq!(r.json()["state"], "deleted");
    assert_eq!(h.seen()[3].method, Method::DELETE);

    // Upstream JSON errors pass through.
    let r = h
        .api("GET", "/api/v1/templates/missing", None, Some(&cookie))
        .await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (StatusCode::NOT_FOUND, "not_found")
    );
}

#[tokio::test]
async fn rejects_routes_outside_the_allowlist() {
    let h = harness().await;
    let cookie = h.login().await;
    let cases = [
        ("POST", "/api/v1/sandboxes/sb1/exec"),
        ("GET", "/api/v1/sandboxes/sb1/terminal"),
        ("GET", "/api/v1/sandboxes/sb1/terminal/other"),
        ("POST", "/api/v1/sandboxes/sb1/processes"),
        ("POST", "/api/v1/sandboxes/sb1/processes/p_1/stdin"),
        ("GET", "/api/v1/sandboxes/sb1/processes/p_1/stream"),
        ("PUT", "/api/v1/sandboxes/sb1/files"),
        ("GET", "/api/v1/sandboxes/sb1/files/watch"),
        ("PATCH", "/api/v1/sandboxes/sb1/env"),
        ("POST", "/api/v1/sandboxes/sb1/expose"),
        ("PUT", "/api/v1/volumes/vol/files"),
        ("DELETE", "/api/v1/volumes/vol"),
        ("POST", "/api/v1/volumes/vol/restore"),
        ("DELETE", "/api/v1/templates/t1"),
        ("POST", "/api/v1/templates/from-build/presign"),
        ("GET", "/api/v1/volumes/vol/commits/c1"),
        ("GET", "/api/preview/sb1/3000/"),
        ("GET", "/api/upload/x"),
        ("GET", "/api/healthz"),
        ("GET", "/api/v1/sandboxes/../templates"),
        ("GET", "/api/v1/sandboxes/%2e%2e/metrics"),
        ("GET", "/api/v1/sandboxes/sb1%2Fexec/metrics"),
        ("GET", "/api/v1/sandboxes//metrics"),
        ("GET", "/api/v1/sandboxes/.hidden"),
        ("GET", "/api/v2/sandboxes"),
        ("GET", "/api/v1"),
    ];
    for (method, path) in cases {
        let r = h.api(method, path, None, Some(&cookie)).await;
        assert!(
            matches!(r.status.as_u16(), 404 | 405),
            "{method} {path} -> {}",
            r.status
        );
        assert!(r.json()["error"].is_string());
    }
    assert!(h.seen().is_empty());

    // Spot-check the documented allowlist.
    let ok = |m: Method, p: &str| {
        let segs: Vec<&str> = p.split('/').collect();
        proxy::route(&m, &segs)
    };
    for p in [
        "diagnostics",
        "regions",
        "runtimes",
        "sandboxes",
        "sandboxes/a",
        "sandboxes/a/metrics",
        "sandboxes/a/logs",
        "sandboxes/a/volumes",
        "sandboxes/a/processes",
        "sandboxes/a/processes/p_1",
        "sandboxes/a/processes/p_1/logs",
        "sandboxes/a/files/list",
        "sandboxes/a/files/stat",
        "templates",
        "templates/t",
        "volumes",
        "volumes/limits",
        "volumes/v",
        "volumes/v/mounts",
        "volumes/v/files",
        "volumes/v/files/stat",
        "volumes/v/files/usage",
        "volumes/v/commits",
        "volumes/v/usage",
    ] {
        assert_eq!(ok(Method::GET, p), Some(proxy::Kind::Json), "{p}");
    }
    assert_eq!(
        ok(Method::GET, "sandboxes/a/files"),
        Some(proxy::Kind::File)
    );
    assert_eq!(
        ok(Method::GET, "volumes/v/files/content"),
        Some(proxy::Kind::File)
    );
    for a in ["start", "stop", "restart", "pause", "resume", "archive"] {
        assert!(ok(Method::POST, &format!("sandboxes/a/{a}")).is_some());
    }
    assert!(ok(Method::PATCH, "sandboxes/a").is_some());
    assert!(ok(Method::POST, "volumes").is_some());
}

#[tokio::test]
async fn file_bytes_are_inert_and_bounded() {
    let h = harness().await;
    let cookie = h.login().await;
    let r = h
        .send(
            "GET",
            "/api/v1/sandboxes/sb1/files?path=/workspace/a.html",
            None,
            Some(&cookie),
            |m| {
                m.insert(header::RANGE, "bytes=0-10".parse().unwrap());
            },
        )
        .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body.as_ref(), b"<script>alert(1)</script>");
    assert_eq!(r.headers[header::CONTENT_TYPE], "application/octet-stream");
    assert_eq!(r.headers[header::CONTENT_DISPOSITION], "attachment");
    assert_eq!(r.headers["x-content-type-options"], "nosniff");
    assert!(
        r.headers["content-security-policy"]
            .to_str()
            .unwrap()
            .contains("sandbox")
    );
    assert_eq!(r.headers[header::ETAG], "\"v1\"");
    assert_eq!(r.headers["x-total-bytes"], "25");
    assert!(r.headers.get(header::SET_COOKIE).is_none());
    assert!(r.headers.get("x-secret").is_none());
    let seen = h.seen();
    assert_eq!(
        seen[0].uri,
        "/v1/sandboxes/sb1/files?path=/workspace/a.html"
    );
    // Range is forwarded for file routes only.
    assert_eq!(seen[0].headers[header::RANGE], "bytes=0-10");

    let r = h
        .api(
            "GET",
            "/api/v1/volumes/big/files/content?path=a",
            None,
            Some(&cookie),
        )
        .await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (StatusCode::PAYLOAD_TOO_LARGE, "preview_too_large")
    );
}

#[tokio::test]
async fn sandbox_edits_recheck_contents_and_use_atomic_replace() {
    let h = harness().await;
    let cookie = h.login().await;
    let file = "/api/v1/sandboxes/sb2/files?path=%2Fworkspace%2Fnote%26a";
    let save = "/api/v1/sandboxes/sb2/files/atomic?path=%2Fworkspace%2Fnote%26a";
    let r = h.api("GET", file, None, Some(&cookie)).await;
    let initial = r.headers[header::ETAG].clone();
    let r = h
        .send("PUT", save, Some(""), Some(&cookie), |m| {
            m.insert(
                header::CONTENT_TYPE,
                "text/plain; charset=utf-8".parse().unwrap(),
            );
            m.insert(header::IF_MATCH, initial.clone());
        })
        .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_ne!(r.headers[header::ETAG], initial);
    let seen = h.seen();
    assert_eq!(seen[1].uri, format!("{}&limit=262145", &file[4..]));
    assert_eq!(seen[2].uri, &save[4..]);
    assert_eq!(seen[2].method, Method::PUT);
    assert!(seen[2].body.is_empty());
    assert!(!seen[2].headers.contains_key(header::COOKIE));

    // The test server still serves the old content.
    let stale = h
        .send("PUT", save, Some("replace"), Some(&cookie), |m| {
            m.insert(header::CONTENT_TYPE, "text/plain".parse().unwrap());
            m.insert(header::IF_MATCH, r.headers[header::ETAG].clone());
        })
        .await;
    assert_eq!(stale.status, StatusCode::PRECONDITION_FAILED);
    assert_eq!(h.seen().len(), 4);
    assert_eq!(h.seen()[3].method, Method::GET);
}

#[tokio::test]
async fn volume_edits_preserve_mode_and_require_a_matching_version() {
    let h = harness().await;
    let cookie = h.login().await;
    let save = "/api/v1/volumes/v/files/content?path=%2Fa";
    let etag = |c: &str| format!("\"{}\"", c.repeat(64)).parse().unwrap();
    for (version, expected) in [("b", 412), ("a", 201)] {
        let r = h
            .send("PUT", save, Some("héllo\r\n"), Some(&cookie), |m| {
                m.insert(header::CONTENT_TYPE, "text/plain".parse().unwrap());
                m.insert(header::IF_MATCH, etag(version));
            })
            .await;
        assert_eq!(r.status.as_u16(), expected);
        if expected == 201 {
            assert_eq!(r.headers[header::ETAG], etag("b"));
        }
    }
    let seen = h.seen();
    assert_eq!(seen.len(), 3);
    assert_eq!(
        seen[2].uri,
        "/v1/volumes/v/files/content?path=%2Fa&mode=640"
    );
    assert_eq!(seen[2].headers[header::IF_MATCH], etag("a"));
    assert_eq!(seen[2].body, "héllo\r\n");
}

#[tokio::test]
async fn reject_unsafe_saves_before_contacting_sandport() {
    let h = harness().await;
    let cookie = h.login().await;
    let sandbox = "/api/v1/sandboxes/sb2/files/atomic?path=/a";
    let volume = "/api/v1/volumes/v/files/content?path=/a";
    let tag = format!("\"{}\"", "a".repeat(64));
    for (url, body, condition, expected) in [
        (sandbox, "text", "", 428),
        (sandbox, "text", "*", 428),
        (sandbox, "a\0b", tag.as_str(), 415),
        (sandbox, &"a".repeat(262145), &tag, 413),
        (volume, &"a".repeat(65537), &tag, 413),
        (&format!("{volume}&at=past"), "text", &tag, 400),
        (&format!("{sandbox}&mode=777"), "text", &tag, 400),
    ] {
        let r = h
            .send("PUT", url, Some(body), Some(&cookie), |m| {
                m.insert(header::CONTENT_TYPE, "text/plain".parse().unwrap());
                if !condition.is_empty() {
                    m.insert(header::IF_MATCH, condition.parse().unwrap());
                }
            })
            .await;
        assert_eq!(r.status.as_u16(), expected, "{url}");
    }
    assert_eq!(
        h.api("PUT", sandbox, Some("text"), None).await.status,
        StatusCode::UNAUTHORIZED
    );
    assert!(h.seen().is_empty());
}

#[tokio::test]
async fn upstream_failures_map_to_json_errors() {
    let h = harness().await;
    let cookie = h.login().await;
    let cases = [
        ("/api/v1/regions", 502, "upstream_auth_failed"),
        ("/api/v1/runtimes", 502, "upstream_redirect"),
        ("/api/v1/diagnostics", 502, "invalid_upstream_response"),
    ];
    for (path, status, code) in cases {
        let r = h.api("GET", path, None, Some(&cookie)).await;
        assert_eq!(
            (r.status.as_u16(), r.code().as_str()),
            (status, code),
            "{path}"
        );
        assert!(r.headers.get(header::LOCATION).is_none());
    }
    let r = h
        .api(
            "POST",
            "/api/v1/sandboxes",
            Some("{not json"),
            Some(&cookie),
        )
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let r = h
        .api(
            "POST",
            "/api/v1/sandboxes",
            Some(&"x".repeat(proxy::REQUEST_LIMIT + 1)),
            Some(&cookie),
        )
        .await;
    assert_eq!(r.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(h.seen().len(), 3);

    // A closed port is unreachable.
    let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = closed.local_addr().unwrap().port();
    drop(closed);
    let config = Config::from_vars(vars(&[(
        "SANDPORT_URL",
        &format!("http://127.0.0.1:{port}"),
    )]))
    .unwrap();
    let down = Harness {
        app: router(Arc::new(App::new(config, auth::SESSION_TTL))),
        log: Log::default(),
        _dist: tempfile::tempdir().unwrap(),
    };
    let cookie = down.login().await;
    let r = down
        .api("GET", "/api/v1/sandboxes", None, Some(&cookie))
        .await;
    assert_eq!(
        (r.status.as_u16(), r.code().as_str()),
        (502, "upstream_unavailable")
    );
}

#[tokio::test]
async fn serves_only_built_ui_assets() {
    let h = harness().await;
    let r = h.api("GET", "/", None, None).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.headers[header::CONTENT_TYPE], "text/html; charset=utf-8");
    assert_eq!(r.headers[header::CACHE_CONTROL], "no-cache");
    let csp = r.headers["content-security-policy"].to_str().unwrap();
    assert!(csp.contains("script-src 'self';"));
    assert!(csp.contains("style-src 'self' 'unsafe-inline'"));
    assert!(csp.contains("frame-ancestors 'none'"));
    assert_eq!(r.headers["x-frame-options"], "DENY");

    let r = h.api("GET", "/assets/index-abc123.js", None, None).await;
    assert_eq!(
        r.headers[header::CONTENT_TYPE],
        "text/javascript; charset=utf-8"
    );
    assert!(
        r.headers[header::CACHE_CONTROL]
            .to_str()
            .unwrap()
            .contains("immutable")
    );
    let r = h.api("GET", "/favicon.svg", None, None).await;
    assert_eq!(r.headers[header::CONTENT_TYPE], "image/svg+xml");

    let r = h.api("GET", "/sandboxes/sb1/files", None, None).await;
    assert_eq!(r.body.as_ref(), b"<!doctype html><div id=root>");

    for path in [
        "/assets/link.js",
        "/assets/missing.js",
        "/assets/../index.html",
        "/../outside.txt",
        "/%2e%2e/outside.txt",
        "/.env",
        "/assets/x.map",
        "/assets/nested/a.js",
        "/other.html",
        "/Cargo.toml",
    ] {
        let r = h.api("GET", path, None, None).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{path}");
    }
    let r = h.api("POST", "/", None, None).await;
    assert_eq!(r.status, StatusCode::METHOD_NOT_ALLOWED);
    let r = h.api("GET", "/api/unknown", None, None).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);

    let config = Config::from_vars(vars(&[("DASHBOARD_DIST", "/nonexistent-dist")])).unwrap();
    let app = router(Arc::new(App::new(config, auth::SESSION_TTL)));
    let res = app
        .oneshot(
            Request::get("/")
                .header(header::HOST, HOST)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
}
