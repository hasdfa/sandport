use axum::{
    body::{Body, to_bytes},
    http::Request,
};
use hyper_rustls::HttpsConnectorBuilder;
use hyper_util::{client::legacy::Client, rt::TokioExecutor};
use std::{io, path::PathBuf, time::Duration};
use url::{Host, Url};

#[derive(clap::Subcommand)]
pub enum Action {
    /// Print, apply or remove the host nftables filter for local Docker sandbox networks.
    Firewall(crate::egress::Firewall),
    /// Check the running service's configuration, storage and capacity.
    Doctor,
    /// List a page of sandboxes, including total and has_more.
    List {
        #[arg(long, default_value_t = 50, value_parser = clap::value_parser!(u16).range(1..=200))]
        limit: u16,
        #[arg(long, default_value_t = 0)]
        offset: usize,
    },
    /// Inspect a sandbox.
    Inspect { id: String },
    /// Read recent container logs.
    Logs {
        id: String,
        #[arg(long, default_value_t = 200, value_parser = clap::value_parser!(u16).range(1..=2000))]
        tail: u16,
    },
    /// Show current resource usage.
    Metrics { id: String },
    /// Stop a sandbox, preserving its files.
    Stop { id: String },
    /// Start a stopped sandbox.
    Start { id: String },
    /// Take an offline snapshot of a stopped Sandport data directory.
    Backup {
        archive: PathBuf,
        #[arg(long, default_value = "./sandport-data")]
        data: PathBuf,
    },
    /// Restore a trusted backup to an empty directory.
    Restore {
        archive: PathBuf,
        #[arg(long)]
        data: PathBuf,
    },
    /// Check an offline archive without restoring it.
    VerifyBackup { archive: PathBuf },
}

fn origin(raw: &str) -> io::Result<String> {
    let bad = || io::Error::other("SANDPORT_URL must be an HTTPS origin or loopback HTTP address");
    let url = Url::parse(raw).map_err(|_| bad())?;
    let local = match url.host() {
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        Some(Host::Domain("localhost")) => true,
        _ => false,
    };
    if !(url.scheme() == "https" || (url.scheme() == "http" && local))
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.path() != "/"
    {
        return Err(bad());
    }
    Ok(url.origin().ascii_serialization())
}

impl Action {
    fn request(&self) -> io::Result<(&'static str, String)> {
        let (id, method, suffix) = match self {
            Self::Doctor => return Ok(("GET", "/v1/diagnostics".into())),
            Self::List { limit, offset } => {
                return Ok((
                    "GET",
                    format!("/v1/sandboxes?paginated=true&limit={limit}&offset={offset}"),
                ));
            }
            Self::Inspect { id } => (id, "GET", String::new()),
            Self::Metrics { id } => (id, "GET", "/metrics".into()),
            Self::Logs { id, tail } => (id, "GET", format!("/logs?tail={tail}")),
            Self::Stop { id } => (id, "POST", "/stop".into()),
            Self::Start { id } => (id, "POST", "/start".into()),
            _ => return Err(io::Error::other("Expected an online command")),
        };
        if !id
            .strip_prefix("sbx_")
            .is_some_and(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Err(io::Error::other("Expected a Sandport sandbox ID"));
        }
        Ok((method, format!("/v1/sandboxes/{id}{suffix}")))
    }
}

pub fn run(action: Action, key: String) -> io::Result<()> {
    let raw = match std::env::var("SANDPORT_URL") {
        Ok(value) => value,
        Err(std::env::VarError::NotPresent) => "http://127.0.0.1:8787".into(),
        Err(_) => return Err(io::Error::other("Invalid SANDPORT_URL")),
    };
    let url = origin(&raw)?;
    let (method, path) = action.request()?;
    if key.len() < 24 {
        return Err(io::Error::other("Set SANDPORT_KEY to the service key"));
    }
    let req = Request::builder()
        .method(method)
        .uri(format!("{url}{path}"))
        .header("authorization", format!("Bearer {key}"))
        .body(Body::empty())
        .map_err(|_| io::Error::other("Invalid service address or key"))?;
    let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            tokio::time::timeout(Duration::from_secs(60), async {
                #[allow(
                    deprecated,
                    reason = "use the same ring provider as the server and PostgreSQL client"
                )]
                let provider = rustls::crypto::ring::default_provider();
                let tls = HttpsConnectorBuilder::new()
                    .with_provider_and_webpki_roots(provider)
                    .map_err(io::Error::other)?
                    .https_or_http()
                    .enable_http1()
                    .build();
                let client = Client::builder(TokioExecutor::new()).build(tls);
                let res = client.request(req).await.map_err(|_| {
                    io::Error::other("Cannot reach Sandport. Check SANDPORT_URL and TLS.")
                })?;
                if !res.status().is_success() {
                    return Err(io::Error::other(format!(
                        "Sandport returned {}",
                        res.status()
                    )));
                }
                let bytes = to_bytes(Body::new(res.into_body()), 32 << 20)
                    .await
                    .map_err(|_| io::Error::other("Invalid or oversized response"))?;
                serde_json::from_slice::<serde_json::Value>(&bytes).map_err(io::Error::other)
            })
            .await
            .map_err(|_| io::Error::other("Sandport request timed out"))?
        })?;
    println!("{}", serde_json::to_string_pretty(&result)?);
    Ok(())
}

#[test]
fn management_key_only_goes_to_an_explicit_trusted_origin() {
    for s in [
        "http://example.org",
        "https://x@y",
        "file:///tmp/x",
        "https://x/path",
        "https://x?q",
        "http://127.0.0.1.example.org",
    ] {
        assert!(origin(s).is_err());
    }
    assert_eq!(
        origin("https://example.org/").unwrap(),
        "https://example.org"
    );
    assert_eq!(origin("http://[::1]:8787").unwrap(), "http://[::1]:8787");
    assert!(
        Action::Stop {
            id: "../anything".into()
        }
        .request()
        .is_err()
    );
}
