use super::{
    container_runtime, docker, engine, engine_command, invoke, unavailable, wrong_runtime,
};
use crate::{Config, Result, Sandbox, image::Image};
use regex::Regex;
use std::{
    collections::HashSet, fs::File, io, path::Path, process::Stdio, sync::LazyLock, time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    time::sleep,
};
use tokio_util::io::SyncIoBridge;

const CAPABILITIES: [&str; 15] = [
    "AUDIT_WRITE",
    "CHOWN",
    "DAC_OVERRIDE",
    "FOWNER",
    "FSETID",
    "KILL",
    "MKNOD",
    "NET_BIND_SERVICE",
    "NET_RAW",
    "SETFCAP",
    "SETGID",
    "SETPCAP",
    "SETUID",
    "SYS_ADMIN",
    "SYS_CHROOT",
];

const LOG_LIMIT: usize = 64 << 10;
// The guest prints this first. Docker's own start errors lack it and can name host paths.
const LOG_START: &[u8] = b"sandport-build\n";

// Kata drops all output once an attached stdin closes, so the context arrives as a mounted file.
const SCRIPT: &str = r#"set -eu
exec </dev/null
echo sandport-build >&2
work=/var/lib/buildkit
mkdir "$HOME" "$work/context"
/.sandport --unpack /context.tgz "$work/context"
# Kata mounts the guest's own cgroups read-only. runc needs them for RUN.
mount -o remount,rw /sys/fs/cgroup 2>/dev/null || true
export BUILDKITD_FLAGS="--root $work/state --oci-worker-snapshotter=overlayfs"
export BUILDCTL_CONNECT_RETRIES_MAX=60
# A second deadline, in case Sandport is gone.
timeout 600 buildctl-daemonless.sh build --progress=plain --frontend=dockerfile.v0 --opt "filename=$1" \
  --local "context=$work/context" --local "dockerfile=$work/context" \
  --output type=docker,force-compression=true,compression=uncompressed
"#;

// Always drains the input, so a build cannot block on its own output.
async fn read_log(mut input: impl AsyncRead + Unpin, log: &mut Vec<u8>) -> io::Result<()> {
    let mut start = [0; LOG_START.len()];
    let started = input.read_exact(&mut start).await.is_ok() && start == LOG_START;
    let mut chunk = [0; 8192];
    loop {
        let size = input.read(&mut chunk).await?;
        if size == 0 {
            return Ok(());
        }
        if started {
            log.extend_from_slice(&chunk[..size]);
            if log.len() > 2 * LOG_LIMIT {
                // One byte over the limit records that something was dropped.
                log.drain(..log.len() - LOG_LIMIT - 1);
            }
        }
    }
}

// The end of the log as plain text. A build controls every byte of it.
pub(crate) fn log_text(log: &[u8]) -> String {
    // Terminal escapes, then Unicode characters that reorder or break lines.
    static UNSAFE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\x1b\[[0-?]*[ -/]*[@-~]|[\u{2028}-\u{202e}\u{2066}-\u{2069}]").unwrap()
    });
    let tail = &log[log.len().saturating_sub(LOG_LIMIT)..];
    let text = String::from_utf8_lossy(tail);
    let text = UNSAFE.replace_all(&text, "");
    let mut text = text.replace("\r\n", "\n").replace('\r', "\n");
    text.retain(|c| !c.is_control() || matches!(c, '\n' | '\t'));
    // Each invalid byte became three.
    let start = text.ceil_char_boundary(text.len().saturating_sub(LOG_LIMIT));
    let text = text[start..].trim_end();
    if start > 0 || log.len() > LOG_LIMIT {
        format!("[earlier output omitted]\n{text}")
    } else {
        text.to_owned()
    }
}

fn container(c: &Config, template: &str) -> Sandbox {
    let mut b = Sandbox::default();
    b.id = format!("build-{}", template.trim_start_matches("tpl_"));
    b.backend = c.backend.clone();
    b
}

pub(crate) async fn cleanup(c: &Config, template: &str) -> Result<()> {
    let b = container(c, template);
    // Docker waits ten seconds for a busy Kata guest, kills its VM and can still report a failure.
    for _ in 0..3 {
        if b.cleanup().await.is_ok() {
            return Ok(());
        }
        sleep(Duration::from_secs(1)).await;
    }
    b.cleanup().await.map(drop)
}

// A previous server can leave a builder or its network behind after the template already failed.
pub(crate) async fn leftovers(c: &Config) -> Result<HashSet<String>> {
    let filter = format!("label=sandport.build={}", engine::probe_marker(&c.dir));
    let format = r#"{{.Label "sandport.id"}}"#;
    let filter = ["--filter", &filter, "--format", format];
    let guests = docker(&[&["ps", "-a"], filter.as_slice()].concat()).await?;
    let networks = docker(&[&["network", "ls"], filter.as_slice()].concat()).await?;
    Ok(guests
        .lines()
        .chain(networks.lines())
        .filter_map(|id| id.strip_prefix("build-"))
        .map(|id| format!("tpl_{id}"))
        .collect())
}

pub(crate) async fn cleanup_until_gone(c: &Config, template: &str) {
    while cleanup(c, template).await.is_err() {
        eprintln!(
            "{}",
            serde_json::json!({"event":"build_cleanup_failed","id":template})
        );
        sleep(Duration::from_secs(5)).await;
    }
}

pub(crate) async fn build(
    c: &Config,
    template: &str,
    dockerfile: &str,
    dir: &Path,
    log: &mut Vec<u8>,
) -> Result<File> {
    let builder = c.builder.as_ref().ok_or_else(unavailable)?;
    let runtime = container_runtime(&c.backend).ok_or_else(unavailable)?;
    let b = container(c, template);
    let name = b.container();
    let label = format!("sandport.id={}", b.id);
    let marker = engine::probe_marker(&c.dir);
    let owner = format!("sandport.build={marker}");
    let runtime_arg = format!("--runtime={runtime}");
    let cpu = builder.cpu.to_string();
    let memory = format!("{}m", builder.ram);
    let state = format!(
        "/var/lib/buildkit:exec,size={}m",
        u64::from(builder.ram) * 3 / 4
    );
    let guest = format!(
        "type=bind,src={},target=/.sandport,readonly",
        c.executable.display()
    );
    let context = format!(
        "type=bind,src={},target=/context.tgz,readonly",
        dir.join("context.tgz").display()
    );
    let network = if c.internet {
        b.create_network(true, Some(&marker)).await?
    } else {
        "none".into()
    };
    let resolver = if c.internet {
        Some(super::write_resolver(c, &dir.join("resolv.conf"), ",readonly").await?)
    } else {
        None
    };
    // The root filesystem is read-only, so memory bounds everything a build writes.
    let mut args = vec![
        "create",
        "--name",
        &name,
        "--label",
        &label,
        "--label",
        &owner,
        &runtime_arg,
        "--network",
        &network,
        "--pull=never",
        "--log-driver=none",
        "--read-only",
        "--tmpfs",
        &state,
        "--tmpfs=/run:size=64m",
        "--tmpfs=/tmp:size=64m",
        "--cpus",
        &cpu,
        "--memory",
        &memory,
        "--memory-swap",
        &memory,
        "--pids-limit=4096",
        "--cap-drop=ALL",
        "--security-opt=apparmor=unconfined",
        "--env=HOME=/var/lib/buildkit/home",
        "--mount",
        &guest,
        "--mount",
        &context,
    ];
    for cap in CAPABILITIES {
        args.extend(["--cap-add", cap]);
    }
    if c.backend == "gvisor" {
        // Docker's filter blocks calls that runc makes to the gVisor kernel. runsc filters its own host calls.
        args.push("--security-opt=seccomp=unconfined");
    }
    if let Some(mount) = &resolver {
        args.extend(["--mount", mount]);
    }
    args.extend([
        "--entrypoint=/bin/sh",
        &builder.image,
        "-c",
        SCRIPT,
        "sandport-build",
        dockerfile,
    ]);
    let created = invoke(&args, &[]).await?;
    if !created.status.success() {
        return Err(unavailable());
    }
    let format = r#"{{index .Config.Labels "sandport.id"}} {{.Id}} {{.HostConfig.Runtime}}"#;
    let data = docker(&["inspect", "--type", "container", "--format", format, &name]).await?;
    let (owner_and_id, actual) = data.rsplit_once(' ').ok_or_else(unavailable)?;
    if actual != runtime {
        return Err(wrong_runtime(runtime));
    }
    let id = super::owned_object(owner_and_id.as_bytes(), &b.id)?;

    let mut child = engine_command()
        .args(["start", "--attach", id])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let limit = builder.bytes();
    let mut output = child.stdout.take().unwrap().take(limit + 1);
    let mut file = tokio::fs::File::from_std(tempfile::tempfile_in(dir)?);
    let image = async {
        if tokio::io::copy(&mut output, &mut file).await? > limit {
            return Err(io::Error::other("Image too large"));
        }
        Ok(())
    };
    tokio::try_join!(image, read_log(child.stderr.take().unwrap(), log))?;
    if !child.wait().await?.success() {
        return Err(unavailable());
    }
    tokio::io::AsyncWriteExt::flush(&mut file).await?;
    Ok(file.into_std().await)
}

pub(crate) async fn load(image: Image, tag: String) -> io::Result<()> {
    let mut child = engine_command()
        .args(["load", "--quiet"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let input = SyncIoBridge::new(child.stdin.take().unwrap());
    tokio::task::spawn_blocking(move || image.write(&tag, input))
        .await
        .map_err(io::Error::other)??;
    if child.wait().await?.success() {
        Ok(())
    } else {
        Err(io::Error::other("Docker rejected the image"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn logs_are_bounded_plain_text_from_the_guest() {
        let mut log = Vec::new();
        let host = b"Error response from daemon: /var/lib/docker/overlay2";
        read_log(&host[..], &mut log).await.unwrap();
        assert!(log.is_empty());

        let mut input = LOG_START.to_vec();
        input.extend(b"\x1b[31mred\x1b[0m\x07 50%\r100%\r\nbad \xff byte\xe2\x80\xae\n");
        read_log(&input[..], &mut log).await.unwrap();
        assert_eq!(log_text(&log), "red 50%\n100%\nbad \u{fffd} byte");

        log.clear();
        let mut input = LOG_START.to_vec();
        for i in 0..100_000 {
            input.extend(format!("line {i}\n").bytes());
        }
        read_log(&input[..], &mut log).await.unwrap();
        assert!(log.len() <= 2 * LOG_LIMIT);
        let text = log_text(&log);
        assert!(text.starts_with("[earlier output omitted]\n"));
        assert!(text.ends_with("\nline 99999"));
        assert!(text.len() <= LOG_LIMIT + 25);
        assert!(log_text(&[0xff; LOG_LIMIT]).len() <= LOG_LIMIT + 25);
        let long = [&[b'x'; LOG_LIMIT][..], b"\ntail\n"].concat();
        assert!(log_text(&long).len() > LOG_LIMIT - 10);
    }
}
