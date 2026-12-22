use super::{
    container_runtime, docker, http, invoke, missing_object, network, owned_object, unavailable,
};
use crate::Result;
use std::{
    env,
    ffi::OsString,
    fs, io,
    net::Ipv4Addr,
    path::{Path, PathBuf},
    sync::OnceLock,
    time::Duration,
};
use tokio::process::Command;

enum Engine {
    Docker { host: Option<OsString> },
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
        Some(Engine::Docker { host: Some(host) }) => {
            cmd.env_remove("DOCKER_CONTEXT").arg("--host").arg(host);
        }
        Some(Engine::Docker { host: None }) => {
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
    subnet: Option<network::DockerSubnet>,
) -> io::Result<()> {
    let direct =
        backend == "docker" && env::var_os("SANDPORT_DOCKER_CLI").as_deref() != Some("1".as_ref());
    if subnet.is_some() && !direct && container_runtime(backend).is_none() {
        return Err(io::Error::other(
            "--docker-subnet requires gVisor, Kata or Docker with the local Engine API",
        ));
    }
    let selected = match backend {
        "local" => return Ok(()),
        "docker" | "gvisor" | "kata" => {
            check_local_docker().await?;
            let mut cli_host = None;
            if direct || subnet.is_some() {
                if let Some(subnet) = subnet {
                    network::configure(subnet)?;
                }
                let host = env::var_os("DOCKER_HOST")
                    .filter(|host| !host.is_empty())
                    .unwrap_or_else(|| "unix:///var/run/docker.sock".into());
                let path = host
                    .as_encoded_bytes()
                    .strip_prefix(b"unix://")
                    .unwrap_or(b"/var/run/docker.sock");
                http::configure(std::os::unix::ffi::OsStrExt::from_bytes(path), direct)?;
                if network::dedicated() && !direct {
                    cli_host = Some(host);
                }
            }
            Engine::Docker { host: cli_host }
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
        Some(Engine::Docker { .. }) if container_runtime(backend).is_some() => {
            check_docker_runtime(backend).await
        }
        Some(Engine::Remote(host)) => pin_remote(dir, host).await,
        _ => Ok(()),
    }
}

async fn check_docker_runtime(backend: &str) -> io::Result<()> {
    let missing = || {
        io::Error::other(if backend == "gvisor" {
            "gVisor requires the runsc runtime registered with Docker"
        } else {
            "Cannot read Docker's runtime configuration for Kata"
        })
    };
    let runtimes = docker(&["info", "--format", "{{json .Runtimes}}"])
        .await
        .map_err(|_| missing())?;
    let names: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str(&runtimes).map_err(|_| missing())?;
    if backend == "gvisor" {
        if !names
            .get("runsc")
            .and_then(|entry| entry["path"].as_str())
            .is_some_and(|s| Path::new(s).ends_with("runsc"))
        {
            return Err(missing());
        }
    } else {
        let runtime = container_runtime(backend).unwrap();
        if let Some(entry) = names.get(runtime) {
            let kata = entry["runtimeType"].as_str().is_some_and(|shim| {
                let path = Path::new(shim);
                shim == runtime || (path.is_absolute() && path.ends_with("containerd-shim-kata-v2"))
            });
            if !kata || !entry["path"].is_null() {
                return Err(io::Error::other(
                    "Docker has an unverified runtime override for io.containerd.kata.v2. Remove the override and use the Kata shim on containerd's PATH",
                ));
            }
        }
    }
    Ok(())
}

pub(crate) fn usable_resolver(ip: Ipv4Addr) -> bool {
    !ip.is_loopback() && !ip.is_unspecified() && !ip.is_multicast() && !ip.is_broadcast()
}

fn resolver_config(explicit: &[Ipv4Addr], host: impl Iterator<Item = String>) -> Result<String> {
    let nameservers = |ips: &[Ipv4Addr]| {
        ips.iter()
            .map(|ip| format!("nameserver {ip}\n"))
            .collect::<String>()
    };
    if !explicit.is_empty() {
        return Ok(nameservers(explicit));
    }
    for text in host {
        let ips: Vec<_> = text
            .lines()
            .filter_map(|line| {
                let mut fields = line.split_whitespace();
                if fields.next()? != "nameserver" {
                    return None;
                }
                fields
                    .next()?
                    .parse()
                    .ok()
                    .filter(|ip| usable_resolver(*ip))
            })
            .collect();
        if !ips.is_empty() {
            return Ok(nameservers(&ips));
        }
    }
    Err(crate::err(
        503,
        "resolver_unavailable",
        "Online gVisor and Kata sandboxes require a reachable IPv4 DNS resolver. Set --sandbox-dns or configure the host resolver",
    ))
}

pub(super) fn sandbox_resolv_conf(explicit: &[Ipv4Addr]) -> Result<String> {
    // The isolated runtimes cannot reach Docker's embedded loopback resolver.
    let host = ["/etc/resolv.conf", "/run/systemd/resolve/resolv.conf"]
        .into_iter()
        .filter_map(|path| fs::read_to_string(path).ok());
    resolver_config(explicit, host)
}

async fn inspect_probe(name: &str, marker: &str) -> Result<Option<(String, String)>> {
    let format = r#"{{index .Config.Labels "sandport.probe"}} {{.Id}} {{.HostConfig.Runtime}}"#;
    let output = invoke(
        &["inspect", "--type", "container", "--format", format, name],
        &[],
    )
    .await?;
    if !output.status.success() {
        return if missing_object(&output.stderr, name) {
            Ok(None)
        } else {
            Err(unavailable())
        };
    }
    let data = String::from_utf8_lossy(&output.stdout);
    let (owner_and_id, runtime) = data
        .trim_end_matches(['\r', '\n'])
        .rsplit_once(' ')
        .ok_or_else(unavailable)?;
    Ok(Some((
        owned_object(owner_and_id.as_bytes(), marker)?.to_owned(),
        runtime.to_owned(),
    )))
}

async fn cleanup_probe(name: &str, marker: &str, create_failed: bool) -> Result<()> {
    // Docker can finish create after the client disconnects.
    for delay in [0, 100, 300] {
        if delay != 0 {
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
        if let Some((id, _)) = inspect_probe(name, marker).await? {
            return docker(&["rm", "-fv", &id]).await.map(drop);
        }
        if !create_failed {
            break;
        }
    }
    Ok(())
}

pub(super) fn probe_marker(dir: &Path) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(dir.as_os_str().as_encoded_bytes()))
}

pub async fn check_kata(image: &str, executable: &Path, dir: &Path) -> io::Result<()> {
    let missing = || {
        io::Error::other(
            "Kata requires a working io.containerd.kata.v2 shim, KVM and a preloaded --image; could not boot and verify the guest kernel",
        )
    };
    let runtime = container_runtime("kata").unwrap();
    // A previous create can complete after Sandport exits. The caller holds the data directory lock.
    let marker = probe_marker(dir);
    let name = format!("sandport-kata-probe-{marker}");
    let label = format!("sandport.probe={marker}");
    cleanup_probe(&name, &marker, false)
        .await
        .map_err(|_| missing())?;
    let mount = format!(
        "type=bind,src={},target=/.sandport,readonly",
        executable.display()
    );
    let created = docker(&[
        "create",
        "--name",
        &name,
        "--label",
        &label,
        "--runtime",
        runtime,
        "--network",
        "none",
        "--pull=never",
        "--cap-drop=ALL",
        "--security-opt=no-new-privileges",
        "--mount",
        &mount,
        "--entrypoint",
        "/.sandport",
        "--",
        image,
        "--kernel-release",
    ])
    .await;
    let result = async {
        if created.is_err() {
            return Ok(false);
        }
        let (id, actual) = inspect_probe(&name, &marker)
            .await?
            .ok_or_else(unavailable)?;
        if actual != runtime {
            return Ok(false);
        }
        let guest = docker(&["start", "-a", &id]).await?;
        Ok::<_, crate::ApiError>(
            !guest.is_empty() && guest.as_bytes() != rustix::system::uname().release().to_bytes(),
        )
    }
    .await;
    let cleanup = cleanup_probe(&name, &marker, created.is_err()).await;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolver_config_uses_the_first_host_file_with_upstream_ipv4() {
        let host = [
            "nameserver 127.0.0.53\nnameserver ::1\n",
            "search internal.example\noptions edns0\nnameserver 10.1.2.3\nnameserver 2001:4860:4860::8888\n",
        ];
        assert_eq!(
            resolver_config(&[], host.into_iter().map(str::to_owned)).unwrap(),
            "nameserver 10.1.2.3\n"
        );
        let error = resolver_config(&[], host[..1].iter().map(|s| s.to_string())).unwrap_err();
        assert_eq!(error.code, "resolver_unavailable");
    }
}
