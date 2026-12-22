use super::{Sandbox, date, now};
use crate::{Result, backend, docker, err};
use futures_util::TryStreamExt;
use serde_json::{Value, json};
use std::{collections::HashMap, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    net::unix::pipe,
    time::timeout,
};
use tokio_util::io::StreamReader;

const MAX: usize = 1 << 20;

// Docker interleaves stdout and stderr with eight-byte frame headers on non-TTY containers.
async fn read_logs(
    mut rx: impl AsyncRead + Unpin,
    framed: bool,
    tail: usize,
) -> std::io::Result<Value> {
    let mut bytes = Vec::new();
    let mut buf = [0; 16384];
    let mut clipped = false;
    let mut left = 0;
    loop {
        if framed && left == 0 {
            let mut header = [0; 8];
            if rx.read(&mut header[..1]).await? == 0 {
                break;
            }
            rx.read_exact(&mut header[1..]).await?;
            if !matches!(header[..4], [1 | 2, 0, 0, 0]) {
                return Err(std::io::Error::other("Invalid Docker log frame"));
            }
            left = u32::from_be_bytes(header[4..].try_into().unwrap()) as usize;
            if left == 0 {
                continue;
            }
        }
        let limit = if framed {
            left.min(buf.len())
        } else {
            buf.len()
        };
        let n = rx.read(&mut buf[..limit]).await?;
        if n == 0 {
            if left > 0 {
                return Err(std::io::Error::other("Incomplete Docker log frame"));
            }
            break;
        }
        if framed {
            left -= n;
        }
        bytes.extend_from_slice(&buf[..n]);
        if bytes.len() > MAX * 2 {
            bytes.drain(..bytes.len() - MAX);
            clipped = true;
        }
    }
    let start = bytes.len().saturating_sub(MAX);
    let text = String::from_utf8_lossy(&bytes[start..]);
    let mut lines = text.lines().rev().take(tail + 1).collect::<Vec<_>>();
    let truncated = clipped || start > 0 || lines.len() > tail;
    lines.truncate(tail);
    lines.reverse();
    Ok(
        json!({"source":"app","sources":["app"],"path":"stdout/stderr","exists":true,"lines":lines,"truncated":truncated}),
    )
}

fn mib(value: &str) -> Option<f64> {
    let v = value.trim();
    let split = v.find(|c: char| c.is_ascii_alphabetic())?;
    let n: f64 = v[..split].trim().parse().ok()?;
    let scale = match &v[split..] {
        "B" => 1.,
        "KiB" => 1024.,
        "MiB" => 1048576.,
        "GiB" => 1073741824.,
        "kB" | "KB" => 1000.,
        "MB" => 1e6,
        "GB" => 1e9,
        _ => return None,
    };
    Some(n * scale / 1048576.)
}

impl Sandbox {
    pub(super) async fn metrics(&self) -> Result<Value> {
        let mut cpu = None;
        let mut used = None;
        let mut limit = None;
        let mut disk = None;
        let mut ts = now();
        if backend::http::enabled() && !matches!(self.state.as_str(), "lost" | "unavailable") {
            let id = self.container_target()?;
            let v = self.metrics.read(&id, self.state == "running").await?;
            (ts, cpu, used, limit, disk) = (v.ts, v.cpu, v.used, v.limit, v.disk);
        } else if self.backend != "local" && !matches!(self.state.as_str(), "lost" | "unavailable")
        {
            let name = self.container();
            if self.state == "running" {
                let format = if self.backend == "podman" {
                    "{{.CPU}}|{{.MemUsage}}"
                } else {
                    "{{.CPUPerc}}|{{.MemUsage}}"
                };
                let stats = docker(&["stats", "--no-stream", "--format", format, &name]).await?;
                if let Some((pct, mem)) = stats.split_once('|') {
                    cpu = pct.trim().trim_end_matches('%').parse::<f64>().ok();
                    if let Some((u, l)) = mem.split_once('/') {
                        used = mib(u);
                        limit = mib(l);
                    }
                }
            }
            if let Ok(bytes) = docker(&[
                "container",
                "inspect",
                "--size",
                "--format",
                "{{.SizeRw}}",
                &name,
            ])
            .await
            {
                disk = bytes.parse::<u64>().ok().map(|n| n as f64 / 1048576.);
            }
        }
        Ok(
            json!({"ts":date(ts),"state":self.state,"cpu_count":self.cpu,"mem_total_mb":self.ram,"disk_total_gb":self.disk,
            "created_at":date(self.created),"started_at":(self.started!=0).then(||date(self.started)),
            "last_activity_at":(self.last!=0).then(||date(self.last.max(self.processes.last_input()))),
            "age_seconds":ts.saturating_sub(self.created).max(0)/1000,
            "cpu_pct":cpu,"mem_used_mb":used,"mem_limit_mb":limit,"disk_used_mb":disk}),
        )
    }

    pub(super) async fn logs(&self, q: &HashMap<String, String>) -> Result<Value> {
        if q.get("source")
            .is_some_and(|s| !matches!(s.as_str(), "app" | ""))
        {
            return Err(err(400, "invalid_source", "Only app logs are available"));
        }
        let tail = q
            .get("tail")
            .map_or(Some(200), |s| s.parse::<usize>().ok())
            .filter(|n| (1..=2000).contains(n))
            .ok_or_else(|| err(400, "invalid_tail", "Use a tail between 1 and 2000"))?;
        let failed = || err(503, "logs_unavailable", "Container logs unavailable");
        let read = async {
            if backend::http::enabled() {
                let id = self
                    .container_target()
                    .map_err(|_| std::io::Error::other("No container"))?;
                let path = format!(
                    "/containers/{id}/logs?stdout=true&stderr=true&tail={}",
                    tail + 1
                );
                let body = backend::http::stream(&path)
                    .await
                    .map_err(|_| std::io::Error::other("Docker logs unavailable"))?;
                let stream = body.into_data_stream().map_err(std::io::Error::other);
                return read_logs(StreamReader::new(stream), true, tail).await;
            }
            let (tx, rx) = pipe::pipe()?;
            let out = tx.into_blocking_fd()?;
            let mut child = backend::engine_command()
                .args(["logs", "--tail", &(tail + 1).to_string(), &self.container()])
                .stdin(Stdio::null())
                .stdout(Stdio::from(out.try_clone()?))
                .stderr(Stdio::from(out))
                .kill_on_drop(true)
                .spawn()?;
            let logs = read_logs(rx, false, tail).await?;
            if !child.wait().await?.success() {
                return Err(std::io::Error::other("Log read failed"));
            }
            Ok(logs)
        };
        timeout(Duration::from_secs(10), read)
            .await
            .map_err(|_| failed())?
            .map_err(|_| failed())
    }
}

#[test]
fn memory_units_are_not_interchangeable() {
    assert_eq!(mib("2 GiB"), Some(2048.));
    assert_eq!(mib("512KiB"), Some(0.5));
    assert_eq!(mib("1MB"), Some(1e6 / 1048576.));
    assert_eq!(mib("--"), None);
}

#[tokio::test]
async fn docker_log_frames_keep_order_and_reject_truncated_output() {
    let bytes = b"\x01\0\0\0\0\0\0\x04a\nb\n\x02\0\0\0\0\0\0\x02c\n";
    let logs = read_logs(bytes.as_slice(), true, 2).await.unwrap();
    assert_eq!(logs["lines"], json!(["b", "c"]));
    assert_eq!(logs["truncated"], true);
    assert!(read_logs(&bytes[..bytes.len() - 1], true, 2).await.is_err());
}
