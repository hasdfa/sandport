use crate::{backend::network::DockerSubnet, store::Store};
use clap::Parser;
use std::{
    fs::{self, File},
    io,
    net::{Ipv4Addr, SocketAddr},
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::PathBuf,
    sync::Arc,
};

pub const BUILDER_IMAGE: &str =
    "moby/buildkit:v0.35.2@sha256:806a47f64ca083ba5729962932a9a5221cce2caf09948e20e671161835091f0c";

// Kata and gVisor build submitted Dockerfiles in a disposable guest instead of the host's builder.
#[derive(Clone)]
pub struct Builder {
    pub image: String,
    pub cpu: u32,
    pub ram: u32,
}

impl Builder {
    pub fn bytes(&self) -> u64 {
        u64::from(self.ram) << 20
    }
}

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
    pub builder: Option<Builder>,
    pub internet: bool,
    pub sandbox_dns: Vec<Ipv4Addr>,
    pub allow_setuid: bool,
    pub store: Arc<Store>,
    pub limits: Limits,
    pub volume_quota: u64,
    pub live_mounts: bool,
    pub warm_pool: u32,
}

#[derive(Clone, clap::Args)]
pub struct Limits {
    /// Maximum number of sandboxes including stopped and archived ones.
    #[arg(long, default_value_t = 64, value_parser = clap::value_parser!(u32).range(1..=4096))]
    pub max_sandboxes: u32,
    /// Total reserved container CPUs, including stopped sandboxes (0 disables).
    #[arg(long, default_value_t = 0)]
    pub max_cpu: u32,
    /// Total reserved container memory in MiB (0 disables).
    #[arg(long, default_value_t = 0)]
    pub max_memory_mb: u32,
    /// Limit new Docker writable layers in GiB. Requires overlay2 with XFS project quotas.
    #[arg(long, default_value_t = 0)]
    pub disk_quota_gb: u32,
}

#[derive(Parser)]
#[command(
    version,
    args_conflicts_with_subcommands = true,
    about = "Sandport Linux sandbox API. Set SANDPORT_KEY to a fresh service secret.",
    after_help = "Start the API with sandport serve [OPTIONS] or sandport [OPTIONS].\nExperimental Kata requires Docker, io.containerd.kata.v2 and KVM. ARM64 is unverified.\nKata does not support --live-mounts, --warm-pool or --disk-quota-gb.\nPodman requires delegated cgroup v2 controllers and supports whole-volume mounts.\nPodman and remote Docker lack previews. Remote Docker also lacks builds and volumes.\nSandbox metadata uses embedded SQLite by default. Set SANDPORT_DATABASE_URL to a dedicated PostgreSQL connection URL to use PostgreSQL. Both modes also require a persistent --data directory."
)]
pub struct Args {
    #[command(subcommand)]
    pub action: Option<crate::admin::Action>,
    /// Bind address for the management API and previews.
    #[arg(long, default_value = "127.0.0.1:8787")]
    pub listen: SocketAddr,
    /// Base URL reachable from clients. Required for non-loopback listeners.
    #[arg(long)]
    origin: Option<String>,
    /// Private directory for persistent state and workspaces.
    #[arg(long, default_value = "./sandport-data")]
    pub data: PathBuf,
    /// Select Docker, Docker with runsc or Kata, rootless Podman, remote Docker over SSH, or local namespaces.
    #[arg(long, default_value="docker",value_parser=["docker","gvisor","kata","podman","docker-remote","local"])]
    backend: String,
    /// Trusted SSH context for docker-remote. Start with empty data and the same executable at the identical remote path.
    #[arg(long)]
    docker_context: Option<String>,
    /// Dedicated unused private IPv4 CIDR (/16 to /28) for /29 bridges on local Docker, gVisor or Kata.
    #[arg(long)]
    pub docker_subnet: Option<DockerSubnet>,
    /// Check the host filter under the selected Docker, gVisor or Kata runtime at startup only.
    /// Removing the table exposes running sandboxes immediately.
    #[arg(long, requires = "docker_subnet")]
    pub require_egress_filter: bool,
    /// Keep this many unused default Docker sandboxes ready within admission limits.
    #[arg(long, default_value_t = 0)]
    warm_pool: u32,
    /// Preloaded container image for the configured template.
    #[arg(long, default_value = "alpine:3.22")]
    image: String,
    /// Name of the preloaded template. The default runs an idle container.
    #[arg(long, default_value = "default")]
    template: String,
    /// Accept image build contexts. Kata and gVisor build them in a disposable guest.
    /// Docker and Podman build on the host kernel, for trusted clients only.
    #[arg(long)]
    builds: bool,
    /// Preloaded BuildKit image for isolated Kata and gVisor builds.
    #[arg(long, requires = "builds", value_name = "IMAGE", default_value = BUILDER_IMAGE, hide_default_value = true)]
    builder_image: String,
    /// CPUs for each isolated build.
    #[arg(long, requires = "builds", default_value_t = 2, value_parser = clap::value_parser!(u32).range(1..=64))]
    build_cpu: u32,
    /// Memory for each isolated build in MiB. It also holds the build's files and bounds the image size.
    #[arg(long, requires = "builds", default_value_t = 8192, value_parser = clap::value_parser!(u32).range(2048..=262144))]
    build_memory_mb: u32,
    /// Enable outbound networking for containers. Rootless Podman requires pasta.
    #[arg(long)]
    internet: bool,
    /// Upstream IPv4 resolver for online Docker, gVisor and Kata sandboxes. Repeat to set more than one.
    #[arg(long, requires = "internet", value_name = "IP")]
    sandbox_dns: Vec<Ipv4Addr>,
    /// Omit no-new-privileges on new non-default template containers for images that require setuid.
    #[arg(long)]
    allow_setuid: bool,
    #[command(flatten)]
    limits: Limits,
    /// Server memory in MiB for the requests and replies of commands and file operations.
    /// One sandbox can use up to 192 MiB of it.
    #[arg(long, default_value_t = 1024, value_parser = clap::value_parser!(u32).range(512..=65536))]
    pub guest_memory_mb: u32,
    /// Maximum live bytes per volume for API writes (0 disables). Mounts require filesystem quotas.
    #[arg(long, default_value_t = 0)]
    volume_quota: u64,
    /// Enable hot mounts under /drives on a dedicated Linux Docker host with mount privileges.
    #[arg(long)]
    live_mounts: bool,
    /// Back up offline data to a new archive after stopping all writers.
    #[arg(long, conflicts_with_all = ["restore","verify_backup"])]
    pub backup: Option<PathBuf>,
    /// Verify and restore an archive into a new or empty private data directory.
    #[arg(long)]
    pub restore: Option<PathBuf>,
    /// Validate an offline backup without restoring it.
    #[arg(long, conflicts_with = "restore")]
    pub verify_backup: Option<PathBuf>,
    /// PEM certificate chain for HTTPS.
    #[arg(long, requires = "tls_key")]
    pub tls_cert: Option<PathBuf>,
    /// PEM private key for HTTPS.
    #[arg(long, requires = "tls_cert")]
    pub tls_key: Option<PathBuf>,
}

pub async fn init(args: &Args, key: String, database: &str) -> io::Result<(Config, File)> {
    let invalid = |s| io::Error::new(io::ErrorKind::InvalidInput, s);
    if key.len() < 24 {
        return Err(invalid(
            "Set SANDPORT_KEY to a random secret of at least 24 characters",
        ));
    }
    if args.backend == "local"
        && (args.builds
            || args.internet
            || args.live_mounts
            || args.limits.max_cpu != 0
            || args.limits.max_memory_mb != 0
            || args.limits.disk_quota_gb != 0
            || args.volume_quota != 0)
    {
        return Err(invalid(
            "Local mode does not support builds, networking, mounts or resource quotas",
        ));
    }
    if args.backend == "local" && rustix::process::geteuid().is_root() {
        return Err(invalid("Local mode requires an unprivileged user"));
    }
    if args.backend != "docker" && args.live_mounts {
        return Err(invalid("Live mounts require --backend docker"));
    }
    if args.warm_pool > 0 {
        if args.backend != "docker" || args.template != "default" || args.live_mounts {
            return Err(invalid(
                "Warm pools require Docker, the default template and no live mounts",
            ));
        }
        let l = &args.limits;
        if args.warm_pool > l.max_sandboxes
            || (l.max_cpu != 0 && args.warm_pool > l.max_cpu / 2)
            || (l.max_memory_mb != 0 && args.warm_pool > l.max_memory_mb / 4096)
        {
            return Err(invalid("Warm pool exceeds sandbox, CPU or memory limits"));
        }
    }
    if args.require_egress_filter && args.internet && args.sandbox_dns.is_empty() {
        return Err(invalid(
            "--require-egress-filter with --internet requires --sandbox-dns",
        ));
    }
    if !args.sandbox_dns.is_empty() {
        if !matches!(args.backend.as_str(), "docker" | "gvisor" | "kata") {
            return Err(invalid("--sandbox-dns requires Docker, gVisor or Kata"));
        }
        if !args
            .sandbox_dns
            .iter()
            .copied()
            .all(crate::backend::usable_resolver)
        {
            return Err(invalid(
                "--sandbox-dns requires a non-loopback unicast IPv4 address",
            ));
        }
    }
    if args.backend == "kata" && args.limits.disk_quota_gb != 0 {
        return Err(invalid("Kata does not support --disk-quota-gb"));
    }
    if args.backend == "podman" && args.limits.disk_quota_gb != 0 {
        return Err(invalid("Rootless Podman does not support --disk-quota-gb"));
    }
    if args.backend == "docker-remote" {
        if args.docker_context.is_none() {
            return Err(invalid("docker-remote requires --docker-context"));
        }
        if args.builds || args.volume_quota != 0 {
            return Err(invalid("docker-remote does not support builds or volumes"));
        }
    } else if args.docker_context.is_some() {
        return Err(invalid("--docker-context requires --backend docker-remote"));
    }
    let builder =
        (args.builds && crate::backend::container_runtime(&args.backend).is_some()).then(|| {
            Builder {
                image: args.builder_image.clone(),
                cpu: args.build_cpu,
                ram: args.build_memory_mb,
            }
        });
    if let Some(b) = &builder {
        if b.image.is_empty() || b.image.starts_with('-') {
            return Err(invalid("Invalid builder image"));
        }
        let l = &args.limits;
        if (l.max_cpu != 0 && b.cpu > l.max_cpu)
            || (l.max_memory_mb != 0 && b.ram > l.max_memory_mb)
        {
            return Err(invalid(
                "An isolated build exceeds --max-cpu or --max-memory-mb. Lower --build-cpu or --build-memory-mb",
            ));
        }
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
    let (dir, lock) = lock_directory(args)?;
    let executable = std::env::current_exe()?;
    if args.backend != "local"
        && [&dir, &executable].iter().any(|path| {
            path.to_str()
                .is_none_or(|s| s.contains([',', '"', '\r', '\n']) || s.trim() != s)
        })
    {
        return Err(invalid("Unsafe container mount path"));
    }
    crate::backend::configure(
        &args.backend,
        args.docker_context.as_deref(),
        &dir,
        args.docker_subnet,
    )
    .await?;
    if args.warm_pool > 0 && !crate::backend::http::direct() {
        return Err(invalid("Warm pools require the local Docker Engine API"));
    }
    if args.backend == "kata" {
        crate::backend::check_kata(&args.image, &executable, &dir).await?;
    }
    if let Some(b) = &builder
        && !crate::backend::image_available(&b.image).await
    {
        return Err(io::Error::other(format!(
            "Isolated builds need a preloaded builder image. Run: docker pull {}",
            b.image
        )));
    }
    let store = Arc::new(Store::connect(&dir, &args.backend, database).await?);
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
            builder,
            internet: args.internet,
            sandbox_dns: args.sandbox_dns.clone(),
            allow_setuid: args.allow_setuid,
            store,
            limits: args.limits.clone(),
            volume_quota: args.volume_quota,
            live_mounts: args.live_mounts,
            warm_pool: args.warm_pool,
        },
        lock,
    ))
}

pub fn lock_directory(args: &Args) -> io::Result<(PathBuf, File)> {
    if args.backup.is_none() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&args.data)?;
    }
    let dir = fs::canonicalize(&args.data)?;
    let meta = dir.metadata()?;
    if !meta.is_dir()
        || meta.mode() & 0o077 != 0
        || meta.uid() != rustix::process::geteuid().as_raw()
    {
        return Err(io::Error::other(
            "Data directory must be private and owned by the service user",
        ));
    }
    let lock = File::open(&dir)?;
    lock.try_lock()
        .map_err(|_| io::Error::other("Data directory is locked"))?;
    Ok((dir, lock))
}

#[cfg(test)]
impl Config {
    pub fn test(dir: PathBuf) -> Self {
        let args = Args::parse_from([
            "sandport",
            "--builds",
            "--origin",
            "https://builder.example",
        ]);
        Self {
            store: Arc::new(Store::Sqlite(
                crate::store::Sqlite::open(&dir, "docker").unwrap(),
            )),
            dir,
            executable: std::env::current_exe().unwrap(),
            backend: args.backend,
            key: crate::id(),
            image: String::new(),
            template: args.template,
            origin: args.origin.unwrap(),
            builds: true,
            builder: None,
            internet: false,
            sandbox_dns: Vec::new(),
            allow_setuid: false,
            limits: args.limits,
            volume_quota: 0,
            live_mounts: false,
            warm_pool: 0,
        }
    }
}
