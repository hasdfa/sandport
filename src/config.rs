use clap::Parser;
use std::{
    fs::{self, File},
    io,
    net::SocketAddr,
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::PathBuf,
};

#[derive(Clone)]
pub struct Config {
    pub dir: PathBuf,
    pub executable: PathBuf,
    pub key: String,
    pub backend: String,
    pub template: String,
    pub image: String,
    pub origin: String,
    pub builds: bool,
    pub internet: bool,
}

#[derive(Parser)]
#[command(
    version,
    about = "Sandport Linux sandbox API. Set SANDPORT_KEY to a fresh service secret."
)]
pub struct Args {
    /// Bind address for the management API and previews.
    #[arg(long, default_value = "127.0.0.1:8787")]
    pub listen: SocketAddr,
    /// Base URL reachable from clients. Required for non-loopback listeners.
    #[arg(long)]
    origin: Option<String>,
    /// Private directory for persistent state and workspaces.
    #[arg(long, default_value = "./sandport-data")]
    data: PathBuf,
    /// Run containers with Docker or offline commands in local namespaces.
    #[arg(long, default_value="docker",value_parser=["local","docker"])]
    backend: String,
    /// Preloaded Docker image for the configured template.
    #[arg(long, default_value = "alpine:3.22")]
    image: String,
    /// Name of the preloaded template. The default runs an idle container.
    #[arg(long, default_value = "default")]
    template: String,
    /// Allow trusted clients to submit Docker build contexts.
    #[arg(long)]
    builds: bool,
    /// Enable outbound networking for Docker sandboxes.
    #[arg(long)]
    internet: bool,
    /// PEM certificate chain for HTTPS.
    #[arg(long, requires = "tls_key")]
    pub tls_cert: Option<PathBuf>,
    /// PEM private key for HTTPS.
    #[arg(long, requires = "tls_cert")]
    pub tls_key: Option<PathBuf>,
}

pub fn init(args: &Args, key: String) -> io::Result<(Config, File)> {
    let invalid = |s| io::Error::new(io::ErrorKind::InvalidInput, s);
    if key.len() < 24 {
        return Err(invalid(
            "Set SANDPORT_KEY to a random secret of at least 24 characters",
        ));
    }
    if args.backend == "local" && (args.builds || args.internet) {
        return Err(invalid("Local supports neither builds nor internet access"));
    }
    if args.backend == "local" && rustix::process::geteuid().is_root() {
        return Err(invalid("Local mode requires an unprivileged user"));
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
    let executable = std::env::current_exe()?;
    if args.backend == "docker"
        && [&dir, &executable].iter().any(|path| {
            path.to_str()
                .is_none_or(|s| s.contains([',', '"', '\r', '\n']) || s.trim() != s)
        })
    {
        return Err(invalid("Unsafe Docker mount path"));
    }
    let lock = File::open(&dir)?;
    lock.try_lock()
        .map_err(|_| invalid("Data directory is locked"))?;
    Ok((
        Config {
            dir,
            executable,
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
