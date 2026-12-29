// Empties staging folders that hold files of other users, which only root can delete.
use super::{docker, engine_command, invoke, unavailable};
use crate::{Config, Result, local};
use std::{path::Path, process::Stdio, sync::OnceLock, time::Duration};
use tokio::time::{sleep, timeout};

const LABEL: &str = "sandport.cleanup";
const NAME: &str = "sandport-cleanup-";
// The helper stops itself after its turn. This also covers an engine that does not answer.
const LIMIT: Duration = local::TURN.saturating_add(Duration::from_secs(20));

struct Cleaner {
    image: String,
    guest: String,
    marker: String,
    podman: bool,
}

static CLEANER: OnceLock<Cleaner> = OnceLock::new();

/// Other backends have no guests with a second UID, or keep their files on another host.
pub(crate) fn configure(c: &Config) {
    if matches!(c.backend.as_str(), "docker" | "gvisor" | "kata" | "podman") {
        let _ = CLEANER.set(Cleaner {
            image: c.image.clone(),
            guest: format!(
                "type=bind,src={},target=/.sandport,readonly",
                c.executable.display()
            ),
            marker: super::engine::probe_marker(&c.dir),
            podman: c.backend == "podman",
        });
    }
}

pub(crate) fn available() -> bool {
    CLEANER.get().is_some()
}

/// Remove helpers that a crash left behind.
pub(crate) async fn remove_leftovers() {
    if let Some(cleaner) = CLEANER.get()
        && cleaner.remove(NAME).await.is_err()
    {
        eprintln!(
            "{}",
            serde_json::json!({"event":"cleanup_helper_not_removed"})
        );
    }
}

/// Returns false if files are left because a guest still writes or the time was up.
pub(crate) async fn empty(dir: &Path) -> std::result::Result<bool, String> {
    let cleaner = CLEANER.get().ok_or("This backend has no cleanup helper")?;
    // Staging names are random. The engine takes no name that starts with a dot.
    let folder = dir.file_name().unwrap_or_default().to_string_lossy();
    let name = format!("{NAME}{}", folder.trim_start_matches('.'));
    let stuck = |_| "Cannot remove the cleanup helper".to_owned();
    // The engine can finish an earlier create after its reply was lost.
    cleaner.remove(&name).await.map_err(stuck)?;
    let result = cleaner.run(&name, dir).await;
    cleaner.remove(&name).await.map_err(stuck)?;
    result
}

fn is_id(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

impl Cleaner {
    fn args(&self, name: &str, dir: &Path) -> Vec<String> {
        let trash = format!("type=bind,src={},target={}", dir.display(), local::TRASH);
        let mut args: Vec<_> = [
            "create",
            "--name",
            name,
            "--label",
            &format!("{LABEL}={}", self.marker),
            "--pull=never",
            // Real root, or root of the rootless user. A remapped root cannot enter the folder.
            "--user=0:0",
            "--userns=host",
            "--cap-drop=ALL",
            // Enter and change folders of any owner and mode.
            "--cap-add=DAC_OVERRIDE",
            // Change modes and delete from sticky folders of any owner.
            "--cap-add=FOWNER",
            "--security-opt=no-new-privileges",
            "--network=none",
            "--read-only",
            "--log-driver=none",
            "--no-healthcheck",
            "--cpus=1",
            "--memory=128m",
            "--pids-limit=64",
            "--workdir=/",
            "--mount",
            &self.guest,
            "--mount",
            &trash,
            "--entrypoint=/.sandport",
        ]
        .map(str::to_owned)
        .into();
        if !self.podman {
            // Only Sandport's own code runs here, as it does on the host. No guest needs isolation.
            args.push("--runtime=runc".into());
        }
        args.extend([self.image.clone(), "--empty-trash".into()]);
        args
    }

    async fn run(&self, name: &str, dir: &Path) -> std::result::Result<bool, String> {
        let args = self.args(name, dir);
        let args: Vec<_> = args.iter().map(String::as_str).collect();
        let created = invoke(&args, &[]).await.map_err(|e| e.message)?;
        let id = String::from_utf8_lossy(&created.stdout);
        if !created.status.success() || !is_id(id.trim()) {
            return Err(reason(&created));
        }
        let child = engine_command()
            .args(["start", "--attach", id.trim()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| e.to_string())?;
        let Ok(output) = timeout(LIMIT, child.wait_with_output()).await else {
            return Ok(false);
        };
        let output = output.map_err(|e| e.to_string())?;
        match output.status.code() {
            Some(0) => Ok(true),
            Some(local::UNFINISHED) => Ok(false),
            _ => Err(reason(&output)),
        }
    }

    async fn remove(&self, name: &str) -> Result<()> {
        let label = format!("label={LABEL}={}", self.marker);
        let name = format!("name={name}");
        let find = [
            "ps",
            "-aq",
            "--no-trunc",
            "--filter",
            &label,
            "--filter",
            &name,
        ];
        let mut result = Ok(());
        for delay in [0, 1, 5] {
            sleep(Duration::from_secs(delay)).await;
            result = async {
                for id in docker(&find).await?.lines() {
                    if !is_id(id) {
                        return Err(unavailable());
                    }
                    docker(&["rm", "-fv", id]).await?;
                }
                Ok(())
            }
            .await;
            if result.is_ok() {
                break;
            }
        }
        result
    }
}

fn reason(output: &std::process::Output) -> String {
    let text = String::from_utf8_lossy(&output.stderr);
    let text: String = text.trim().chars().take(500).collect();
    format!("{}: {text}", output.status)
}
