pub(crate) mod builder;
pub(crate) mod cleaner;
mod engine;
pub(crate) mod http;
pub(crate) mod network;
mod runtime;

use crate::{Config, Result, Sandbox, err, sandbox::now};
pub(crate) use engine::usable_resolver;
pub use engine::{check_kata, configure, engine, engine_command};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::Permissions,
    net::IpAddr,
    os::unix::fs::PermissionsExt,
    process::{Output, Stdio},
    time::Duration,
};
use tokio::{io::AsyncWriteExt, process::Command, time::timeout};

pub(crate) fn container_runtime(backend: &str) -> Option<&'static str> {
    match backend {
        "gvisor" => Some("runsc"),
        "kata" => Some("io.containerd.kata.v2"),
        _ => None,
    }
}

const IMAGE_CAPABILITIES: &[&str] = &[
    "CHOWN",
    "DAC_OVERRIDE",
    "FOWNER",
    "FSETID",
    "KILL",
    "SETGID",
    "SETUID",
    "NET_BIND_SERVICE",
];

// Linux capability names in the order of their UAPI numbers.
const LINUX_CAPABILITIES: &[&str] = &[
    "CHOWN",
    "DAC_OVERRIDE",
    "DAC_READ_SEARCH",
    "FOWNER",
    "FSETID",
    "KILL",
    "SETGID",
    "SETUID",
    "SETPCAP",
    "LINUX_IMMUTABLE",
    "NET_BIND_SERVICE",
    "NET_BROADCAST",
    "NET_ADMIN",
    "NET_RAW",
    "IPC_LOCK",
    "IPC_OWNER",
    "SYS_MODULE",
    "SYS_RAWIO",
    "SYS_CHROOT",
    "SYS_PTRACE",
    "SYS_PACCT",
    "SYS_ADMIN",
    "SYS_BOOT",
    "SYS_NICE",
    "SYS_RESOURCE",
    "SYS_TIME",
    "SYS_TTY_CONFIG",
    "MKNOD",
    "LEASE",
    "AUDIT_WRITE",
    "AUDIT_CONTROL",
    "SETFCAP",
    "MAC_OVERRIDE",
    "MAC_ADMIN",
    "SYSLOG",
    "WAKE_ALARM",
    "BLOCK_SUSPEND",
    "AUDIT_READ",
    "PERFMON",
    "BPF",
    "CHECKPOINT_RESTORE",
];

struct ContainerProfile {
    idle: bool,
    capabilities: &'static [&'static str],
    security_opt: Option<&'static str>,
}

impl ContainerProfile {
    fn idle() -> Self {
        Self {
            idle: true,
            capabilities: &[],
            security_opt: Some("no-new-privileges"),
        }
    }
}

fn podman_capabilities() -> Result<&'static [&'static str]> {
    let last = std::fs::read_to_string("/proc/sys/kernel/cap_last_cap")?
        .trim()
        .parse::<usize>()
        .map_err(|_| unavailable())?;
    LINUX_CAPABILITIES.get(..=last).ok_or_else(|| {
        err(
            503,
            "unavailable",
            "Unrecognized Linux capability on Podman host",
        )
    })
}

fn unavailable() -> crate::ApiError {
    err(503, "unavailable", "Container operation failed")
}

fn create_failed() -> crate::ApiError {
    err(
        503,
        "container_create_failed",
        "Docker rejected sandbox creation",
    )
}

fn missing_object(stderr: &[u8], name: &str) -> bool {
    let reason = String::from_utf8_lossy(stderr);
    reason.contains("No such container")
        || reason.contains("No such object")
        || reason.contains("No such network")
        || reason.contains(&format!("network {name} not found"))
        || (engine() == "podman" && reason.contains("no such container") && reason.contains(name))
}

// The CLI also fails when it loses the daemon, which can still finish the request.
fn refused(output: &Output) -> bool {
    let answer = if engine() == "podman" {
        "Error: "
    } else {
        "Error response from daemon: "
    };
    output.status.code().is_some_and(|code| code != 0)
        && String::from_utf8_lossy(&output.stderr)
            .lines()
            // Exit code 125 adds this prefix, to local errors too.
            .any(|line| {
                line.strip_prefix("docker: ")
                    .unwrap_or(line)
                    .starts_with(answer)
            })
}

async fn invoke(args: &[&str], stdin: &[u8]) -> Result<Output> {
    let run = async {
        let mut child = engine_command()
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let mut input = child.stdin.take().unwrap();
        let write = async move { input.write_all(stdin).await };
        let (output, ()) = tokio::try_join!(child.wait_with_output(), write)?;
        Ok::<_, std::io::Error>(output)
    };
    timeout(Duration::from_secs(20), run)
        .await
        .map_err(|_| unavailable())?
        .map_err(|_| unavailable())
}

pub async fn docker(args: &[&str]) -> Result<String> {
    let out = invoke(args, &[]).await?;
    if !out.status.success() {
        return Err(unavailable());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

pub(crate) async fn image_available(image: &str) -> bool {
    if image.is_empty() {
        return false;
    }
    if http::direct() {
        let name = percent_encoding::utf8_percent_encode(image, percent_encoding::NON_ALPHANUMERIC);
        return http::get(&format!("/images/{name}/json")).await.is_ok();
    }
    docker(&["image", "inspect", "--format", "{{.Id}}", "--", image])
        .await
        .is_ok()
}

pub async fn check_quota_driver() -> Result<()> {
    // Docker's containerd snapshotter can accept --storage-opt size without enforcing it.
    let rows = if http::direct() {
        let data = http::get("/info").await?;
        (data["Driver"] == "overlay2").then(|| data["DriverStatus"].clone())
    } else {
        let driver = docker(&["info", "--format", "{{.Driver}} {{json .DriverStatus}}"]).await?;
        driver
            .strip_prefix("overlay2 ")
            .and_then(|s| serde_json::from_str(s).ok())
    };
    if let Some(rows) = rows
        && let Ok(rows) = serde_json::from_value::<Vec<[String; 2]>>(rows)
        && rows
            .iter()
            .any(|[key, value]| key == "Backing Filesystem" && value == "xfs")
    {
        return Ok(());
    }
    Err(err(
        503,
        "quota_unavailable",
        "Disk quotas require Docker overlay2 on XFS with project quotas",
    ))
}

impl Sandbox {
    fn resolver_file(&self, c: &Config) -> std::path::PathBuf {
        self.path(c).join("resolv.conf")
    }

    fn container_profile(&self, c: &Config, entry: &str) -> ContainerProfile {
        if entry.is_empty() && self.template == "default" && c.template == "default" {
            return ContainerProfile::idle();
        }
        ContainerProfile {
            idle: false,
            capabilities: IMAGE_CAPABILITIES,
            security_opt: (!c.allow_setuid).then_some("no-new-privileges"),
        }
    }

    async fn create_network(&self, internet: bool, owner: Option<&str>) -> Result<String> {
        if network::dedicated() {
            return network::create(self, internet, owner).await;
        }
        let name = self.container();
        let label = format!("sandport.id={}", self.id);
        let mut args = vec!["network", "create", "--label", &label];
        let owner = owner.map(|owner| format!("sandport.build={owner}"));
        if let Some(owner) = &owner {
            args.extend(["--label", owner]);
        }
        if !internet {
            args.push("--internal");
        }
        args.push(&name);
        let output = invoke(&args, &[]).await?;
        if refused(&output) {
            return Err(err(
                503,
                "network_create_failed",
                "Docker could not create the sandbox network",
            ));
        }
        if !output.status.success() {
            return Err(unavailable());
        }
        Ok(name)
    }

    pub fn container(&self) -> String {
        format!("sandport-{}", self.id)
    }

    pub(crate) fn container_target(&self) -> Result<String> {
        if http::direct() {
            let (id, _) = self.generation.split_once('@').ok_or_else(unavailable)?;
            return Ok(id.to_owned());
        }
        Ok(self.container())
    }

    fn local_command(&self, c: &Config, mode: &str) -> Result<Command> {
        let mut cmd = Command::new("/proc/self/exe");
        cmd.arg(mode)
            .env_clear()
            .env("SANDPORT_ENV", serde_json::to_string(&self.env)?)
            .current_dir(self.path(c).join("workspace"))
            .kill_on_drop(true);
        Ok(cmd)
    }

    pub fn command(&self, c: &Config) -> Result<Command> {
        if self.backend == "local" {
            return self.local_command(c, "--local");
        }
        let mut cmd = engine_command();
        cmd.args([
            "exec",
            "-i",
            &self.container_target()?,
            "/.sandport",
            "--guest",
        ]);
        Ok(cmd)
    }

    pub(crate) async fn container_env_keys(&self) -> Result<BTreeSet<String>> {
        if http::direct() {
            return runtime::env_keys(self).await;
        }
        let output = docker(&[
            "inspect", "--type", "container", "--format",
            r#"{{println (index .Config.Labels "sandport.id")}}{{range .Config.Env}}{{println (index (split . "=") 0)}}{{end}}"#,
            &self.container(),
        ]).await?;
        let mut lines = output.lines();
        if lines.next() != Some(&self.id) {
            return Err(unavailable());
        }
        Ok(lines.map(str::to_owned).collect())
    }

    pub async fn inspect(&mut self) -> Result<()> {
        if http::direct() {
            return runtime::inspect(self).await;
        }
        let format = match self.backend.as_str() {
            "podman" => r#"{{index .Config.Labels "sandport.id"}} {{.State.Status}}"#,
            backend if container_runtime(backend).is_some() => {
                r#"{{index .Config.Labels "sandport.id"}} {{.State.Status}} {{.HostConfig.Runtime}} {{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}"#
            }
            _ => {
                r#"{{index .Config.Labels "sandport.id"}} {{.State.Status}} {{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}"#
            }
        };
        let output = invoke(
            &[
                "inspect",
                "--type",
                "container",
                "--format",
                format,
                &self.container(),
            ],
            &[],
        )
        .await?;
        if !output.status.success() {
            if !missing_object(&output.stderr, &self.container()) {
                return Err(unavailable());
            }
            self.observed(false);
            self.state = "lost".into();
            self.ip.clear();
            self.paused = false;
            return Ok(());
        }
        let text = String::from_utf8_lossy(&output.stdout);
        let mut values = text.split_whitespace();
        if values.next() != Some(self.id.as_str()) {
            return Err(unavailable());
        }
        let state = values.next().ok_or_else(unavailable)?;
        if let Some(runtime) = container_runtime(&self.backend)
            && values.next() != Some(runtime)
        {
            return Err(wrong_runtime(runtime));
        }
        self.paused = state == "paused";
        if state == "running" {
            if self.backend != "podman" {
                self.ip = values
                    .next()
                    .and_then(|s| s.parse::<IpAddr>().ok())
                    .ok_or_else(unavailable)?
                    .to_string();
            }
            self.observed(true);
        } else {
            self.observed(false);
            self.ip.clear();
            if self.state != "archived" {
                self.state = "stopped".into();
            }
        }
        Ok(())
    }

    pub async fn start_container(&mut self) -> Result<()> {
        self.transition(if self.paused { "unpause" } else { "start" })
            .await
    }

    pub async fn transition(&mut self, action: &str) -> Result<()> {
        let name = self.container();
        for attempt in 1..=2 {
            let target = if matches!(action, "start" | "unpause")
                && let Some(runtime) = container_runtime(&self.backend)
            {
                let format =
                    r#"{{index .Config.Labels "sandport.id"}} {{.Id}} {{.HostConfig.Runtime}}"#;
                let data =
                    docker(&["inspect", "--type", "container", "--format", format, &name]).await?;
                let (owner_and_id, actual) = data.rsplit_once(' ').ok_or_else(unavailable)?;
                if actual != runtime {
                    return Err(wrong_runtime(runtime));
                }
                owned_object(owner_and_id.as_bytes(), &self.id)?.to_owned()
            } else {
                name.clone()
            };
            let result = if http::direct() {
                runtime::transition(self, action).await
            } else if action == "stop" {
                docker(&["stop", "-t", "5", &name]).await.map(drop)
            } else {
                docker(&[action, &target]).await.map(drop)
            };
            // A lost response can hide a completed transition. Consult Docker before retrying.
            for delay in [0, 100, 300] {
                if delay != 0 {
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                }
                if self.inspect().await.is_ok() {
                    let done = match action {
                        "stop" => self.state == "stopped" && !self.paused,
                        "pause" => self.paused,
                        _ => self.state == "running",
                    };
                    if done {
                        return Ok(());
                    }
                    if self.state == "lost" {
                        return Err(unavailable());
                    }
                    if result.is_err() {
                        break;
                    }
                } else if delay == 300 {
                    return Err(unavailable());
                }
            }
            eprintln!(
                "{}",
                serde_json::json!({"event":"transition_incomplete","id":self.id,"action":action,"attempt":attempt})
            );
            // Never rerun an entrypoint that started successfully and then exited.
            if result.is_ok() || attempt == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
        Err(unavailable())
    }

    pub async fn boot(
        &mut self,
        c: &Config,
        image: &str,
        entry: &str,
        env: &BTreeMap<String, String>,
        mounts: &[String],
        internet: bool,
    ) -> Result<()> {
        if self.backend == "local" {
            let mut cmd = self.local_command(c, "--probe")?;
            let result = timeout(Duration::from_secs(5), cmd.stdin(Stdio::null()).status())
                .await
                .map_err(|_| err(503, "unavailable", "Namespace setup timed out"))??;
            if !result.success() {
                return Err(err(
                    503,
                    "unavailable",
                    "Check unprivileged user namespaces",
                ));
            }
            return Ok(());
        }
        let created = if !entry.is_empty() && entry.trim().is_empty() {
            Err(create_failed())
        } else if http::direct() {
            runtime::create(self, c, image, entry, env, mounts, internet).await
        } else {
            self.create_container(c, image, entry, env, mounts, internet)
                .await
        };
        // Only a missing reply leaves the outcome open. Every refusal has its own code.
        self.creating = if matches!(&created, Err(e) if e.code == "unavailable") {
            now()
        } else {
            0
        };
        created?;
        self.start_container().await
    }

    async fn create_container(
        &self,
        c: &Config,
        image: &str,
        entry: &str,
        env: &BTreeMap<String, String>,
        mounts: &[String],
        internet: bool,
    ) -> Result<()> {
        let resolver = if internet && container_runtime(&self.backend).is_some() {
            Some(write_resolver(c, &self.resolver_file(c), "").await?)
        } else {
            None
        };
        let name = self.container();
        let label = format!("sandport.id={}", self.id);
        let podman = self.backend == "podman";
        let network = if podman {
            if internet { "pasta" } else { "none" }.to_owned()
        } else {
            self.create_network(internet, None).await?
        };
        let cpu = self.cpu.to_string();
        let ram = format!("{}m", self.ram);
        let guest = format!(
            "type=bind,source={},target=/.sandport,readonly",
            c.executable.display()
        );
        let profile = self.container_profile(c, entry);
        let mut args = vec![
            "create",
            "--name",
            &name,
            "--label",
            &label,
            "--network",
            &network,
            "--pull=never",
            "--init",
            // The engine starts each health check from the host, outside the sandbox's CPU limit.
            "--no-healthcheck",
            "--cpus",
            &cpu,
            "--memory",
            &ram,
            "--pids-limit",
            "512",
            "--log-opt",
            "max-size=10m",
            "--env-file",
            "/dev/stdin",
            "--mount",
            &guest,
        ];
        if podman && !profile.idle {
            // Podman grants --cap-add even to non-root users. Only narrow its defaults.
            for cap in podman_capabilities()? {
                if !profile.capabilities.contains(cap) {
                    args.extend(["--cap-drop", cap]);
                }
            }
        } else {
            args.push("--cap-drop=ALL");
            for cap in profile.capabilities {
                args.extend(["--cap-add", cap]);
            }
        }
        if let Some(opt) = profile.security_opt {
            args.extend(["--security-opt", opt]);
        }
        if podman {
            args.extend(["--http-proxy=false", "--log-driver=k8s-file"]);
        } else {
            args.extend(["--log-opt", "max-file=2"]);
        }
        let runtime_arg;
        if let Some(runtime) = container_runtime(&self.backend) {
            runtime_arg = format!("--runtime={runtime}");
            args.push(&runtime_arg);
        }
        if let Some(mount) = &resolver {
            args.extend(["--mount", mount]);
        }
        let dns: Vec<_> = c.sandbox_dns.iter().map(|ip| ip.to_string()).collect();
        let dns_label;
        if resolver.is_some() && network::dedicated() {
            dns_label = format!("sandport.dns={}", dns.join(","));
            args.extend(["--label", &dns_label]);
        }
        if self.backend == "docker" && internet {
            args.extend(dns.iter().flat_map(|ip| ["--dns", ip.as_str()]));
        }
        let quota = format!("size={}G", self.disk);
        if c.limits.disk_quota_gb > 0 {
            args.extend(["--storage-opt", &quota]);
        }
        args.extend(mounts.iter().map(String::as_str));
        let workspace;
        if !entry.is_empty() {
            let mut words = entry.split_whitespace();
            args.extend(["--entrypoint", words.next().ok_or_else(unavailable)?, image]);
            args.extend(words);
        } else if profile.idle {
            // Podman requires an existing workdir. Bind the sandbox's private directory.
            if podman && !self.mounts.iter().any(|m| m["mount_path"] == "/workspace") {
                workspace = format!(
                    "type=bind,src={},target=/workspace",
                    self.path(c).join("workspace").display()
                );
                args.extend(["--mount", &workspace]);
            }
            args.extend([
                "--workdir=/workspace",
                "--entrypoint",
                "/.sandport",
                image,
                "--idle",
            ]);
        } else {
            args.push(image);
        }
        let mut vars = String::new();
        for (k, v) in env {
            vars.push_str(k);
            vars.push('=');
            vars.push_str(v);
            vars.push('\n');
        }
        let output = invoke(&args, vars.as_bytes()).await?;
        if refused(&output) {
            if c.limits.disk_quota_gb > 0 {
                let reason = String::from_utf8_lossy(&output.stderr).to_ascii_lowercase();
                if ["storage-opt", "storage option", "quota", "size option"]
                    .iter()
                    .any(|needle| reason.contains(needle))
                {
                    return Err(err(
                        503,
                        "quota_unavailable",
                        "Docker storage driver rejected the disk quota",
                    ));
                }
            }
            return Err(create_failed());
        }
        if !output.status.success() {
            return Err(unavailable());
        }
        Ok(())
    }

    // Reports whether a container was there to remove.
    pub async fn cleanup(&self) -> Result<bool> {
        if http::direct() {
            return runtime::cleanup(self).await;
        }
        let mut found = false;
        if self.backend != "local" {
            let name = self.container();
            for (kind, label) in [("container", ".Config.Labels"), ("network", ".Labels")] {
                if self.backend == "podman" && kind == "network" {
                    continue;
                }
                let id = if self.backend == "podman" {
                    ".ID"
                } else {
                    ".Id"
                };
                let format = format!(r#"{{{{index {label} "sandport.id"}}}} {{{{{id}}}}}"#);
                let out = invoke(
                    &["inspect", "--type", kind, "--format", &format, &name],
                    &[],
                )
                .await?;
                if !out.status.success() {
                    if missing_object(&out.stderr, &name) {
                        continue;
                    }
                    return Err(unavailable());
                }
                let object = owned_object(&out.stdout, &self.id)?;
                found |= kind == "container";
                let args = if kind == "container" {
                    ["rm", "-fv", object]
                } else {
                    ["network", "rm", object]
                };
                let removed = invoke(&args, &[]).await?;
                if !removed.status.success() && !missing_object(&removed.stderr, object) {
                    return Err(unavailable());
                }
            }
        }
        Ok(found)
    }
}

async fn write_resolver(c: &Config, path: &std::path::Path, options: &str) -> Result<String> {
    let contents = engine::sandbox_resolv_conf(&c.sandbox_dns)?;
    tokio::fs::write(path, contents).await?;
    // The data directory is private and the guest UID can differ from the service UID.
    tokio::fs::set_permissions(path, Permissions::from_mode(0o666)).await?;
    Ok(format!(
        "type=bind,src={},target=/etc/resolv.conf{options}",
        path.display()
    ))
}

fn wrong_runtime(runtime: &str) -> crate::ApiError {
    err(
        503,
        "unavailable",
        &format!("Container is not configured for {runtime}"),
    )
}

fn owned_object<'a>(output: &'a [u8], sid: &str) -> Result<&'a str> {
    let text = std::str::from_utf8(output).map_err(|_| unavailable())?;
    let Some((label, id)) = text.trim().split_once(' ') else {
        return Err(unavailable());
    };
    if label != sid || id.len() != 64 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(unavailable());
    }
    Ok(id)
}

#[test]
fn cleanup_uses_only_label_matched_full_object_ids() {
    let id = "f".repeat(64);
    let output = format!("sbx_test {id}\n");
    assert_eq!(owned_object(output.as_bytes(), "sbx_test").unwrap(), id);
    assert!(owned_object(output.as_bytes(), "sbx_foreign").is_err());
    assert!(owned_object(b"sbx_test name", "sbx_test").is_err());
}
