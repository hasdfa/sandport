use crate::{Config, Result, Sandbox, err};
use std::{
    collections::BTreeMap,
    net::IpAddr,
    process::{Output, Stdio},
    time::Duration,
};
use tokio::{io::AsyncWriteExt, process::Command, time::timeout};

fn unavailable() -> crate::ApiError {
    err(503, "unavailable", "Docker operation failed")
}

async fn invoke(args: &[&str], stdin: &[u8]) -> Result<Output> {
    let run = async {
        let mut child = Command::new("docker")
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

pub async fn check_quota_driver() -> Result<()> {
    // Docker's containerd snapshotter can accept --storage-opt size without enforcing it.
    let driver = docker(&["info", "--format", "{{.Driver}} {{json .DriverStatus}}"]).await?;
    if let Some(status) = driver.strip_prefix("overlay2 ")
        && let Ok(rows) = serde_json::from_str::<Vec<[String; 2]>>(status)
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
    pub fn container(&self) -> String {
        format!("sandport-{}", self.id)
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
        let mut cmd = Command::new("docker");
        cmd.args(["exec", "-i", &self.container(), "/.sandport", "--guest"]);
        Ok(cmd)
    }

    pub async fn inspect(&mut self) -> Result<()> {
        let format = r#"{{index .Config.Labels "sandport.id"}} {{.State.Status}} {{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}"#;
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
            if !String::from_utf8_lossy(&output.stderr).contains("No such") {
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
        self.paused = state == "paused";
        if state == "running" {
            self.ip = values
                .next()
                .and_then(|s| s.parse::<IpAddr>().ok())
                .ok_or_else(unavailable)?
                .to_string();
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
            let result = if action == "stop" {
                docker(&["stop", "-t", "5", &name]).await
            } else {
                docker(&[action, &name]).await
            };
            // A lost CLI response can hide a completed transition. Consult Docker before retrying.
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
        let name = self.container();
        let label = format!("sandport.id={}", self.id);
        let mut network = vec!["network", "create", "--label", &label];
        if !internet {
            network.push("--internal");
        }
        network.push(&name);
        docker(&network).await?;
        let cpu = self.cpu.to_string();
        let ram = format!("{}m", self.ram);
        let guest = format!(
            "type=bind,source={},target=/.sandport,readonly",
            c.executable.display()
        );
        let mut args = vec![
            "create",
            "--name",
            &name,
            "--label",
            &label,
            "--network",
            &name,
            "--pull=never",
            "--init",
            "--cap-drop=MKNOD",
            "--cpus",
            &cpu,
            "--memory",
            &ram,
            "--pids-limit",
            "512",
            "--log-opt",
            "max-size=10m",
            "--log-opt",
            "max-file=2",
            "--env-file",
            "/dev/stdin",
            "--mount",
            &guest,
        ];
        let quota = format!("size={}G", self.disk);
        if c.limits.disk_quota_gb > 0 {
            args.extend(["--storage-opt", &quota]);
        }
        args.extend(mounts.iter().map(String::as_str));
        if !entry.is_empty() {
            let mut words = entry.split_whitespace();
            args.extend(["--entrypoint", words.next().ok_or_else(unavailable)?, image]);
            args.extend(words);
        } else if self.template == "default" && c.template == "default" {
            args.extend([
                "--security-opt=no-new-privileges",
                "--cap-drop=ALL",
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
        if !output.status.success() {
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
            return Err(unavailable());
        }
        self.start_container().await
    }

    pub async fn cleanup(&self) -> Result<()> {
        if self.backend == "docker" {
            let name = self.container();
            for (kind, label) in [("container", ".Config.Labels"), ("network", ".Labels")] {
                let format = format!(r#"{{{{index {label} "sandport.id"}}}} {{{{.Id}}}}"#);
                let out = invoke(
                    &["inspect", "--type", kind, "--format", &format, &name],
                    &[],
                )
                .await?;
                if !out.status.success() {
                    let reason = String::from_utf8_lossy(&out.stderr);
                    if reason.contains("No such")
                        || reason.contains(&format!("network {name} not found"))
                    {
                        continue;
                    }
                    return Err(unavailable());
                }
                let object = owned_object(&out.stdout, &self.id)?;
                let args = if kind == "container" {
                    ["rm", "-fv", object]
                } else {
                    ["network", "rm", object]
                };
                let removed = invoke(&args, &[]).await?;
                if !removed.status.success() {
                    let reason = String::from_utf8_lossy(&removed.stderr);
                    if !reason.contains("No such")
                        && !reason.contains(&format!("network {object} not found"))
                    {
                        return Err(unavailable());
                    }
                }
            }
        }
        Ok(())
    }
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
