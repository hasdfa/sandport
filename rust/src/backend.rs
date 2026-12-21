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

impl Sandbox {
    pub fn container(&self) -> String {
        format!("sandport-{}", self.id)
    }

    fn local_command(&self, c: &Config, mode: &str) -> Result<Command> {
        let mut cmd = Command::new(c.dir.join("guest"));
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
            self.state = "running".into();
        } else {
            self.ip.clear();
            if self.state != "archived" {
                self.state = "stopped".into();
            }
        }
        Ok(())
    }

    pub async fn start_container(&mut self) -> Result<()> {
        let action = if self.paused { "unpause" } else { "start" };
        docker(&[action, &self.container()]).await?;
        self.inspect().await?;
        if self.state != "running" {
            return Err(unavailable());
        }
        Ok(())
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
            "type=bind,source={}/guest,target=/.sandport,readonly",
            c.dir.display()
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
        if !invoke(&args, vars.as_bytes()).await?.status.success() {
            return Err(unavailable());
        }
        self.start_container().await
    }

    pub async fn cleanup(&self) -> Result<()> {
        if self.backend == "docker" {
            let name = self.container();
            for (args, missing) in [
                (["rm", "-fv", name.as_str()], "No such container"),
                (["network", "rm", name.as_str()], "not found"),
            ] {
                let out = invoke(&args, &[]).await?;
                if !out.status.success() && !String::from_utf8_lossy(&out.stderr).contains(missing)
                {
                    return Err(unavailable());
                }
            }
        }
        Ok(())
    }
}
