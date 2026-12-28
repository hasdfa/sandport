use super::{
    Held, Operation, UNIT, WIRE_LIMIT, failed,
    files::file_error,
    response,
    search::{Entry, Snapshot, snapshot},
};
use crate::{Result, err};
use axum::{
    body::Body,
    response::{IntoResponse, Response},
};
use futures_util::{StreamExt, stream};
use serde_json::json;
use std::{
    io::{self, Write},
    path::Path,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout},
};
use tokio_util::{io::ReaderStream, sync::CancellationToken};

fn changed(out: &mut impl Write, path: &Path, entry: &Entry) -> io::Result<()> {
    let data = json!({"path":path.to_string_lossy(),"ts":entry.ts,"type":entry.kind});
    writeln!(out, "event: change\ndata: {data}\n")
}

fn changes(out: &mut impl Write, before: &Snapshot, after: &Snapshot) -> io::Result<()> {
    for (name, entry) in after {
        if before.get(name) != Some(entry) {
            changed(out, name, entry)?;
        }
    }
    for (name, entry) in before {
        if !after.contains_key(name) {
            changed(out, name, entry)?;
        }
    }
    writeln!(out, "event: heartbeat\ndata: ok\n")
}

pub(super) fn serve(op: &Operation) -> io::Result<()> {
    let path = Path::new(&op.path);
    let mut out = io::BufWriter::new(io::stdout().lock());
    let mut before = match snapshot(path, true) {
        Ok(s) => s,
        Err(e) => {
            let e = file_error(e);
            let error = json!({"Status":e.status,"Body":{"code":e.code,"error":e.message},"Data":null,"Total":0});
            return writeln!(out, "{error}");
        }
    };
    writeln!(out, "ready\nevent: ready\ndata: ok\n")?;
    out.flush()?;
    let end = Instant::now() + Duration::from_millis(op.timeout_ms.min(300_000));
    let interval = Duration::from_millis(op.interval_ms.clamp(100, 60_000));
    let mut fd = libc::pollfd {
        fd: libc::STDIN_FILENO,
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        // The host keeps stdin open only while the HTTP stream is alive.
        let delay = interval.min(end.saturating_duration_since(Instant::now()));
        // SAFETY: fd is a valid, writable single-element pollfd buffer.
        if unsafe { libc::poll(&mut fd, 1, delay.as_millis().max(1) as i32) } != 0
            || Instant::now() >= end
        {
            return Ok(());
        }
        let after = match snapshot(path, true) {
            Ok(s) => s,
            Err(e) => return writeln!(out, "event: error\ndata: {}\n", file_error(e).code),
        };
        changes(&mut out, &before, &after)?;
        out.flush()?;
        before = after;
    }
}

pub(super) async fn stream(
    // Held until the stream ends.
    child: (Child, Held),
    mut stdin: ChildStdin,
    stdout: ChildStdout,
    token: CancellationToken,
    mut input: Vec<u8>,
    timeout_ms: u64,
) -> Result<Response> {
    let mut reader = BufReader::new(stdout.take(WIRE_LIMIT as u64));
    let mut status = Vec::new();
    input.push(b'\n');
    let ready = async {
        stdin.write_all(&input).await?;
        let mut line = (&mut reader).take(UNIT as u64);
        line.read_until(b'\n', &mut status).await
    };
    tokio::select! {
        _ = token.cancelled() => return Err(err(409, "sandbox_not_running", "Watch canceled")),
        _ = tokio::time::sleep(Duration::from_secs(30)) => return Err(err(504, "timeout", "Watch startup timed out")),
        result = ready => result.map_err(|_| failed())?,
    };
    if status != b"ready\n" {
        return response(&Operation::default(), status, child.1);
    }
    let body = stream::unfold(
        (ReaderStream::new(reader), child, stdin),
        |mut state| async move { state.0.next().await.map(|chunk| (chunk, state)) },
    )
    .take_until(async move {
        tokio::select! {
            _ = token.cancelled() => {},
            _ = tokio::time::sleep(Duration::from_millis(timeout_ms)) => {},
        }
    });
    Ok((
        [
            ("content-type", "text/event-stream"),
            ("x-accel-buffering", "no"),
        ],
        Body::from_stream(body),
    )
        .into_response())
}
