use super::{container_runtime, docker, http, network};
use std::{
    env, fs, io,
    net::Ipv4Addr,
    path::{Path, PathBuf},
    sync::OnceLock,
};
use tokio::process::Command;

enum Engine {
    Docker,
    Podman,
    Remote(String),
}

static ENGINE: OnceLock<Engine> = OnceLock::new();

pub fn engine() -> &'static str {
    if matches!(ENGINE.get(), Some(Engine::Podman)) {
        "podman"
    } else {
        "docker"
    }
}

pub fn engine_command() -> Command {
    let mut cmd = Command::new(engine());
    match ENGINE.get() {
        Some(Engine::Podman) => {
            cmd.env_remove("CONTAINER_HOST")
                .env_remove("CONTAINER_CONNECTION")
                .arg("--remote=false");
        }
        Some(Engine::Remote(host)) => {
            cmd.env_remove("DOCKER_CONTEXT")
                .env_remove("DOCKER_HOST")
                .env_remove("DOCKER_TLS")
                .env_remove("DOCKER_TLS_VERIFY")
                .args(["--host", host]);
        }
        Some(Engine::Docker) => {
            cmd.env("DOCKER_CONTEXT", "default");
        }
        _ => {}
    }
    cmd
}

pub async fn configure(
    backend: &str,
    context: Option<&str>,
    dir: &Path,
    subnet: Option<&str>,
) -> io::Result<()> {
    let direct =
        backend == "docker" && env::var_os("SANDPORT_DOCKER_CLI").as_deref() != Some("1".as_ref());
    if subnet.is_some() && !direct {
        return Err(io::Error::other(
            "--docker-subnet requires the local Docker Engine API",
        ));
    }
    let selected = match backend {
        "local" => return Ok(()),
        "docker" | "gvisor" | "kata" => {
            check_local_docker().await?;
            if direct {
                if let Some(subnet) = subnet {
                    network::configure(subnet)?;
                }
                let host = env::var_os("DOCKER_HOST").unwrap_or_default();
                let path = host
                    .as_encoded_bytes()
                    .strip_prefix(b"unix://")
                    .unwrap_or(b"/var/run/docker.sock");
                http::configure(std::os::unix::ffi::OsStrExt::from_bytes(path))?;
            }
            Engine::Docker
        }
        "podman" => Engine::Podman,
        "docker-remote" => Engine::Remote(ssh_host(context.unwrap_or_default()).await?),
        _ => return Err(io::Error::other("Unknown backend")),
    };
    ENGINE
        .set(selected)
        .map_err(|_| io::Error::other("Engine already configured"))?;
    match ENGINE.get() {
        Some(Engine::Podman) => check_podman().await,
        Some(Engine::Docker) if backend == "gvisor" => {
            let missing =
                || io::Error::other("gVisor requires the runsc runtime registered with Docker");
            let runtimes = docker(&["info", "--format", "{{json .Runtimes}}"])
                .await
                .map_err(|_| missing())?;
            let names: serde_json::Value =
                serde_json::from_str(&runtimes).map_err(|_| missing())?;
            if !names["runsc"]["path"]
                .as_str()
                .is_some_and(|s| Path::new(s).ends_with("runsc"))
            {
                return Err(missing());
            }
            Ok(())
        }
        Some(Engine::Remote(host)) => pin_remote(dir, host).await,
        _ => Ok(()),
    }
}

pub fn host_resolv_conf() -> io::Result<String> {
    // The isolated runtimes cannot reach Docker's embedded loopback resolver.
    for path in ["/etc/resolv.conf", "/run/systemd/resolve/resolv.conf"] {
        let Ok(text) = fs::read_to_string(path) else {
            continue;
        };
        let mut resolvers = String::new();
        for line in text.lines() {
            let mut fields = line.split_whitespace();
            if fields.next() == Some("nameserver")
                && let Some(ip) = fields.next().and_then(|s| s.parse::<Ipv4Addr>().ok())
                && !ip.is_loopback()
                && !ip.is_unspecified()
            {
                resolvers.push_str(&format!("nameserver {ip}\n"));
            }
        }
        if !resolvers.is_empty() {
            return Ok(resolvers);
        }
    }
    Err(io::Error::other(
        "gVisor and Kata with --internet require a reachable non-loopback IPv4 resolver in /etc/resolv.conf or /run/systemd/resolve/resolv.conf",
    ))
}

pub async fn check_kata(image: &str, executable: &Path) -> io::Result<()> {
    let missing = || {
        io::Error::other(
            "Kata requires a working io.containerd.kata.v2 shim, KVM and a preloaded --image; could not boot and verify the guest kernel",
        )
    };
    let runtime = container_runtime("kata").unwrap();
    let mount = format!(
        "type=bind,src={},target=/.sandport,readonly",
        executable.display()
    );
    let id = docker(&[
        "create",
        "--runtime",
        runtime,
        "--network",
        "none",
        "--pull=never",
        "--mount",
        &mount,
        "--entrypoint",
        "/.sandport",
        "--",
        image,
        "--kernel-release",
    ])
    .await
    .map_err(|_| missing())?;
    if id.len() != 64 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(missing());
    }
    let result = async {
        if docker(&[
            "inspect",
            "--type",
            "container",
            "--format",
            "{{.HostConfig.Runtime}}",
            &id,
        ])
        .await?
            != runtime
        {
            return Ok(false);
        }
        let guest = docker(&["start", "-a", &id]).await?;
        Ok::<_, crate::ApiError>(
            !guest.is_empty() && guest.as_bytes() != rustix::system::uname().release().to_bytes(),
        )
    }
    .await;
    let cleanup = docker(&["rm", "-fv", &id]).await;
    if !matches!(result, Ok(true)) || cleanup.is_err() {
        return Err(missing());
    }
    Ok(())
}

async fn check_local_docker() -> io::Result<()> {
    let invalid = || {
        io::Error::other(
            "Local Docker requires the default context and a Unix socket. For SSH use --backend docker-remote --docker-context NAME",
        )
    };
    let host = env::var_os("DOCKER_HOST").unwrap_or_default();
    let context = env::var_os("DOCKER_CONTEXT").unwrap_or_default();
    if (!host.is_empty() && !host.as_encoded_bytes().starts_with(b"unix:///"))
        || (!context.is_empty() && context != "default")
    {
        return Err(invalid());
    }
    // Let the CLI read its own config, which can also contain registry credentials.
    let config = env::var_os("DOCKER_CONFIG")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|p| PathBuf::from(p).join(".docker")));
    if context.is_empty()
        && host.is_empty()
        && let Some(path) = config
        && path.join("config.json").try_exists()?
        && docker(&["context", "show"]).await.map_err(|_| invalid())? != "default"
    {
        return Err(invalid());
    }
    Ok(())
}

async fn check_podman() -> io::Result<()> {
    let missing = || {
        io::Error::other(
            "Podman requires a local rootless installation with delegated cgroup v2 cpu, memory and pids controllers",
        )
    };
    if rustix::process::geteuid().is_root() {
        return Err(missing());
    }
    let info = docker(&["info", "--format", "json"])
        .await
        .map_err(|_| missing())?;
    let value: serde_json::Value = serde_json::from_str(&info).map_err(|_| missing())?;
    let host = &value["host"];
    if host["serviceIsRemote"] != false
        || host["security"]["rootless"] != true
        || host["cgroupVersion"] != "v2"
        || !host["cgroupControllers"]
            .as_array()
            .is_some_and(|controllers| {
                ["cpu", "memory", "pids"]
                    .iter()
                    .all(|wanted| controllers.iter().any(|v| v == wanted))
            })
    {
        return Err(missing());
    }
    Ok(())
}

async fn ssh_host(context: &str) -> io::Result<String> {
    let invalid = || io::Error::other("Specify a trusted Docker SSH context with --docker-context");
    if context.is_empty()
        || context.starts_with('-')
        || !context
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
    {
        return Err(invalid());
    }
    // Resolve once. Editing the CLI context must not redirect a running service.
    let host = docker(&[
        "context",
        "inspect",
        "--format",
        "{{.Endpoints.docker.Host}}",
        context,
    ])
    .await
    .map_err(|_| invalid())?;
    let ssh = regex::Regex::new(
        r"^ssh://([a-zA-Z0-9_][a-zA-Z0-9_.-]*@)?[a-zA-Z0-9][a-zA-Z0-9_.-]*(:[0-9]+)?/?$",
    )
    .unwrap();
    if !ssh.is_match(&host) {
        return Err(invalid());
    }
    Ok(host)
}

async fn pin_remote(dir: &Path, host: &str) -> io::Result<()> {
    use sha2::{Digest, Sha256};
    let id = docker(&["info", "--format", "{{.ID}}"])
        .await
        .ok()
        .filter(|s| {
            !s.is_empty()
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-:".contains(&b))
        })
        .ok_or_else(|| io::Error::other("Cannot identify the remote Docker daemon"))?;
    let identity = hex::encode(Sha256::digest(format!("{host}\n{id}")));
    // The templates directory travels with the portable database in offline backups.
    let path = dir.join("templates/.docker-remote");
    // A missing marker on existing data must never silently adopt a different daemon.
    if fs::read_dir(dir)?.next().is_none() {
        fs::create_dir_all(dir.join("templates"))?;
        crate::save_json(&path, &identity).map_err(|e| io::Error::other(e.message))?;
    }
    if fs::read(&path)
        .ok()
        .and_then(|b| serde_json::from_slice::<String>(&b).ok())
        .as_deref()
        != Some(&identity)
    {
        return Err(io::Error::other(
            "Remote Docker identity missing or changed. Use the original daemon and SSH context",
        ));
    }
    Ok(())
}
