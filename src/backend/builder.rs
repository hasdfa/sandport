use super::{
    container_runtime, docker, engine, engine_command, invoke, unavailable, wrong_runtime,
};
use crate::{Config, Result, Sandbox, image::Image};
use std::{fs::File, io, path::Path, process::Stdio, time::Duration};
use tokio::{io::AsyncReadExt, time::sleep};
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

// Kata drops all output once an attached stdin closes, so the context arrives as a mounted file.
const SCRIPT: &str = r#"set -eu
exec </dev/null
work=/var/lib/buildkit
mkdir "$HOME" "$work/context"
/.sandport --unpack /context.tgz "$work/context"
# Kata mounts the guest's own cgroups read-only. runc needs them for RUN.
mount -o remount,rw /sys/fs/cgroup || true
export BUILDKITD_FLAGS="--root $work/state --oci-worker-snapshotter=overlayfs"
export BUILDCTL_CONNECT_RETRIES_MAX=60
# A second deadline, in case Sandport is gone.
timeout 600 buildctl-daemonless.sh build --progress=plain --frontend=dockerfile.v0 --opt "filename=$1" \
  --local "context=$work/context" --local "dockerfile=$work/context" \
  --output type=docker,force-compression=true,compression=uncompressed
"#;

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
    b.cleanup().await
}

// A previous server can leave a builder behind after its template already failed.
pub(crate) async fn cleanup_all(c: &Config) -> Result<()> {
    let filter = format!("label=sandport.build={}", engine::probe_marker(&c.dir));
    let format = r#"{{.Label "sandport.id"}}"#;
    let ids = docker(&["ps", "-a", "--filter", &filter, "--format", format]).await?;
    for id in ids.lines().filter_map(|id| id.strip_prefix("build-")) {
        cleanup(c, id).await?;
    }
    Ok(())
}

pub(crate) async fn build(
    c: &Config,
    template: &str,
    dockerfile: &str,
    dir: &Path,
) -> Result<File> {
    let builder = c.builder.as_ref().ok_or_else(unavailable)?;
    let runtime = container_runtime(&c.backend).ok_or_else(unavailable)?;
    let b = container(c, template);
    let name = b.container();
    let label = format!("sandport.id={}", b.id);
    let owner = format!("sandport.build={}", engine::probe_marker(&c.dir));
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
        b.create_network(true).await?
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
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let limit = builder.bytes();
    let mut output = child.stdout.take().unwrap().take(limit + 1);
    let mut file = tokio::fs::File::from_std(tempfile::tempfile_in(dir)?);
    let size = tokio::io::copy(&mut output, &mut file).await?;
    if size > limit || !child.wait().await?.success() {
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
