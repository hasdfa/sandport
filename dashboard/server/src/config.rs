use axum::http::Uri;
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, net::SocketAddr, path::PathBuf};

pub const MIN_PASSWORD_CHARS: usize = 16;
const MIN_DISTINCT_CHARS: usize = 8;

pub struct Config {
    /// `scheme://authority[/prefix]` without a trailing slash.
    pub upstream: String,
    pub key: String,
    pub password: [u8; 32],
    pub listen: SocketAddr,
    pub dist: PathBuf,
    /// Accepted `Host` header values, lowercase.
    pub hosts: Vec<String>,
    /// Accepted `Origin` header values.
    pub origins: Vec<String>,
    pub secure: bool,
}

impl Config {
    pub fn from_vars(var: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        let upstream =
            upstream(&var("SANDPORT_URL").unwrap_or_else(|| "http://127.0.0.1:8787".into()))?;
        let key = var("SANDPORT_KEY").unwrap_or_default();
        if key.is_empty() || !key.bytes().all(|b| b.is_ascii_graphic()) {
            return Err("SANDPORT_KEY is required and must be printable ASCII".into());
        }
        let password = var("DASHBOARD_PASSWORD").unwrap_or_default();
        if password.chars().count() < MIN_PASSWORD_CHARS
            || password.chars().collect::<BTreeSet<_>>().len() < MIN_DISTINCT_CHARS
        {
            return Err(format!(
                "DASHBOARD_PASSWORD is required: use at least {MIN_PASSWORD_CHARS} characters with {MIN_DISTINCT_CHARS} distinct ones"
            ));
        }
        if password == key {
            return Err("DASHBOARD_PASSWORD must differ from SANDPORT_KEY".into());
        }
        let listen: SocketAddr = var("DASHBOARD_LISTEN")
            .unwrap_or_else(|| "127.0.0.1:8788".into())
            .parse()
            .map_err(|_| "DASHBOARD_LISTEN must be an IP:port address")?;
        let mut hosts = vec![listen.to_string()];
        let (origins, secure) = match var("DASHBOARD_ORIGIN").filter(|s| !s.is_empty()) {
            Some(raw) => {
                let (origin, authority) = public_origin(&raw)?;
                let secure = origin.starts_with("https://");
                hosts.insert(0, authority);
                (vec![origin], secure)
            }
            None => {
                if !listen.ip().is_loopback() {
                    return Err(
                        "Set DASHBOARD_ORIGIN when DASHBOARD_LISTEN is not a loopback address"
                            .into(),
                    );
                }
                hosts.push(format!("localhost:{}", listen.port()));
                (hosts.iter().map(|h| format!("http://{h}")).collect(), false)
            }
        };
        Ok(Self {
            upstream,
            key,
            password: Sha256::digest(password.as_bytes()).into(),
            listen,
            dist: var("DASHBOARD_DIST")
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "../dist".into())
                .into(),
            hosts,
            origins,
            secure,
        })
    }
}

fn upstream(raw: &str) -> Result<String, String> {
    let bad = || "SANDPORT_URL must be an http(s) origin with an optional path".to_string();
    let uri: Uri = raw.parse().map_err(|_| bad())?;
    let authority = uri.authority().ok_or_else(bad)?;
    if !matches!(uri.scheme_str(), Some("http" | "https"))
        || authority.as_str().contains('@')
        || uri.query().is_some()
        || raw.contains('#')
    {
        return Err(bad());
    }
    Ok(format!(
        "{}://{}{}",
        uri.scheme_str().unwrap_or_default(),
        authority,
        uri.path().trim_end_matches('/')
    ))
}

/// Returns the browser-form origin (default port omitted) and the expected `Host` value.
fn public_origin(raw: &str) -> Result<(String, String), String> {
    let bad = || "DASHBOARD_ORIGIN must look like https://dashboard.example.com".to_string();
    let uri: Uri = raw.parse().map_err(|_| bad())?;
    let scheme = uri.scheme_str().map(str::to_ascii_lowercase);
    let authority = uri.authority().ok_or_else(bad)?;
    if !matches!(scheme.as_deref(), Some("http" | "https"))
        || authority.as_str().contains('@')
        || !matches!(uri.path(), "" | "/")
        || uri.query().is_some()
        || raw.contains('#')
    {
        return Err(bad());
    }
    let scheme = scheme.unwrap_or_default();
    let host = authority.host().to_ascii_lowercase();
    let default = if scheme == "https" { 443 } else { 80 };
    let authority = match authority.port_u16() {
        Some(port) if port != default => format!("{host}:{port}"),
        _ => host,
    };
    Ok((format!("{scheme}://{authority}"), authority))
}
