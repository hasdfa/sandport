mod guest;
mod routes;
mod streams;

use crate::{App, Result, Sandbox, err, id};
use base64::{Engine, engine::general_purpose::STANDARD};
use chrono::Utc;
pub use guest::serve;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, VecDeque},
    io,
    process::Stdio,
    sync::{
        Arc, LazyLock, Mutex,
        atomic::{AtomicI64, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout},
    sync::{mpsc, oneshot, watch},
    time::timeout,
};
use tokio_util::sync::CancellationToken;

const MAX_RECORDS: usize = 16;
const LOG_BYTES: usize = 256 << 10;
const MAX_INPUT: usize = 64 << 10;
const TERMINAL_BACKLOG: u64 = 128 << 10;
static SHUTDOWN: LazyLock<CancellationToken> = LazyLock::new(CancellationToken::new);

pub fn shutdown() {
    SHUTDOWN.cancel();
}

#[derive(Clone, Copy, Serialize, Deserialize)]
struct Size {
    cols: u16,
    rows: u16,
}

#[derive(Serialize, Deserialize)]
struct Launch {
    cmd: Vec<String>,
    cwd: String,
    env: BTreeMap<String, String>,
    #[serde(default)]
    env_delta: BTreeMap<String, Option<String>>,
    pty: bool,
    size: Size,
    timeout_ms: u64,
}

#[derive(Serialize, Deserialize)]
enum Control {
    Stdin { data: String, close: bool },
    Signal { number: i32, group: bool },
    Resize(Size),
}

#[derive(Serialize, Deserialize)]
enum Ack {
    Ok,
    Failed,
    UnsupportedEof,
}

#[derive(Serialize, Deserialize)]
enum Event {
    Started(i32),
    Failed,
    Ack(Ack),
    Data {
        stderr: bool,
        bytes: String,
    },
    Exit {
        code: i32,
        signal: Option<i32>,
        timed_out: bool,
    },
}

#[derive(Default)]
struct Log {
    data: VecDeque<u8>,
    end: u64,
}

impl Log {
    fn append(&mut self, data: &[u8]) {
        self.end += data.len() as u64;
        let keep = &data[data.len().saturating_sub(LOG_BYTES)..];
        self.data
            .drain(..(self.data.len() + keep.len()).saturating_sub(LOG_BYTES));
        self.data.extend(keep);
    }

    fn read(&self, offset: &mut u64, limit: usize) -> (Vec<u8>, u64) {
        let start = self.end - self.data.len() as u64;
        let dropped = start.saturating_sub(*offset);
        let index = (*offset).saturating_sub(start).min(self.data.len() as u64) as usize;
        let data = self
            .data
            .range(index..(index + limit).min(self.data.len()))
            .copied()
            .collect::<Vec<_>>();
        *offset += dropped + data.len() as u64;
        (data, dropped)
    }
}

#[derive(Default)]
struct Record {
    stdout: Log,
    stderr: Log,
    exited_at: i64,
    exit_code: i32,
    signal: Option<i32>,
    timed_out: bool,
}

impl Record {
    fn running(&self) -> bool {
        self.exited_at == 0
    }

    fn status(&self) -> Value {
        let mut v =
            json!({"running":self.running(),"exit_code":self.exit_code,"timed_out":self.timed_out});
        if let Some(signal) = self.signal {
            v["signal"] = signal.into();
        }
        v
    }
}

struct Process {
    last_input: Arc<AtomicI64>,
    handle: String,
    pid: i32,
    cmd: Vec<String>,
    pty: bool,
    started_at: i64,
    record: watch::Sender<Record>,
    // Stdout bytes the terminal socket has taken, or u64::MAX without one.
    sent: watch::Sender<u64>,
    commands: mpsc::Sender<(Control, oneshot::Sender<Ack>)>,
    stop: CancellationToken,
}

impl Process {
    fn info(&self) -> Value {
        let r = self.record.borrow();
        let mut v = json!({"handle":self.handle,"pid":self.pid,"cmd":self.cmd,"pty":self.pty,
            "started_at":self.started_at,"exited_at":r.exited_at,
            "stdout_len":r.stdout.end,"stderr_len":r.stderr.end});
        v.as_object_mut()
            .unwrap()
            .append(r.status().as_object_mut().unwrap());
        v
    }

    async fn control(&self, action: Control) -> Result<()> {
        self.deliver(action, Duration::from_secs(5)).await
    }

    async fn deliver(&self, action: Control, limit: Duration) -> Result<()> {
        let activity = matches!(&action, Control::Stdin { data, .. } if !data.is_empty());
        let (tx, rx) = oneshot::channel();
        let unavailable = || {
            err(
                409,
                "process_unavailable",
                "Process exited or could not accept input",
            )
        };
        self.commands
            .try_send((action, tx))
            .map_err(|_| unavailable())?;
        match timeout(limit, rx).await {
            Ok(Ok(Ack::Ok)) => (),
            Ok(Ok(Ack::UnsupportedEof)) => {
                return Err(err(
                    409,
                    "pty_eof_unsupported",
                    "Closing PTY stdin requires canonical mode with an enabled EOF character",
                ));
            }
            _ => return Err(unavailable()),
        }
        if activity {
            self.last_input
                .fetch_max(Utc::now().timestamp_millis(), Ordering::Relaxed);
        }
        Ok(())
    }
}

#[derive(Clone, Default)]
pub struct Processes(
    Arc<Mutex<VecDeque<Arc<Process>>>>,
    Arc<AtomicI64>,
    Arc<tokio::sync::Mutex<()>>,
);

impl Processes {
    pub fn last_input(&self) -> i64 {
        self.1.load(Ordering::Relaxed)
    }
}

struct Helper {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    frame: Vec<u8>,
}

impl Helper {
    async fn read(&mut self) -> io::Result<Event> {
        // read_until retains a partial frame across select! cancellation.
        (&mut self.output)
            .take(((32 << 10) - self.frame.len()) as u64)
            .read_until(b'\n', &mut self.frame)
            .await?;
        if self.frame.last() != Some(&b'\n') {
            return Err(io::Error::other("Incomplete guest event"));
        }
        let event = serde_json::from_slice(&self.frame)?;
        self.frame.clear();
        Ok(event)
    }

    async fn monitor(
        mut self,
        proc: Arc<Process>,
        mut commands: mpsc::Receiver<(Control, oneshot::Sender<Ack>)>,
    ) {
        let mut pending = None;
        let mut sent = proc.sent.subscribe();
        let (code, signal, timed_out) = loop {
            // Buffered events spend no budget, so a flood of them could hold this thread.
            tokio::task::consume_budget().await;
            // A terminal waits for its client, so output cannot outrun the retained log.
            let end = proc.record.borrow().stdout.end;
            let behind = end.saturating_sub(*sent.borrow_and_update()) > TERMINAL_BACKLOG;
            tokio::select! {
                _ = proc.stop.cancelled() => break (137, Some(9), false),
                _ = SHUTDOWN.cancelled() => break (137, Some(9), false),
                msg = commands.recv(), if pending.is_none() => {
                    let Some((action, ack)) = msg else { break (137, Some(9), false); };
                    if ack.is_closed() { continue; }
                    let mut data = serde_json::to_vec(&action).unwrap();
                    data.push(b'\n');
                    if !matches!(timeout(Duration::from_secs(2), self.input.write_all(&data)).await, Ok(Ok(()))) {
                        break (125, None, false);
                    }
                    pending = Some(ack);
                }
                _ = sent.changed(), if behind => {}
                event = self.read(), if !behind => match event {
                    Ok(Event::Data { stderr, bytes }) => {
                        let Ok(bytes) = STANDARD.decode(bytes) else { break (125, None, false); };
                        proc.record.send_modify(|r| {
                            let log = if stderr { &mut r.stderr } else { &mut r.stdout };
                            log.append(&bytes);
                        });
                    }
                    Ok(Event::Ack(reply)) => {
                        if let Some(ack) = pending.take() { let _ = ack.send(reply); }
                    }
                    Ok(Event::Exit { code, signal, timed_out }) => break (code, signal, timed_out),
                    _ => break (125, None, false),
                }
            }
        };
        // Record the exit before refusing input, so that a refusal can be told from a failure.
        proc.record.send_modify(|r| {
            r.exited_at = Utc::now().timestamp();
            r.exit_code = code;
            r.signal = signal;
            r.timed_out = timed_out;
        });
        drop(self.input);
        drop(self.output);
        drop(commands);
        drop(pending);
        let _ = timeout(Duration::from_secs(3), self.child.wait()).await;
    }
}

impl App {
    // Launches queue here, not on the sandbox lease: a stalled guest would block maintenance.
    async fn launch(&self, b: &Sandbox, mut launch: Launch) -> Result<Arc<Process>> {
        let _launching = b.processes.2.lock().await;
        if b.token.is_cancelled() {
            return Err(err(409, "sandbox_not_running", "Sandbox not running"));
        }
        let evict = {
            let rows = b.processes.0.lock().unwrap();
            if rows.len() >= MAX_RECORDS {
                let Some(i) = rows.iter().position(|p| !p.record.borrow().running()) else {
                    return Err(err(409, "process_limit", "Sandbox process limit reached"));
                };
                Some(i)
            } else {
                None
            }
        };
        launch.env_delta = b.env_delta.clone();
        let mut data = vec![0];
        serde_json::to_writer(&mut data, &launch)?;
        data.push(b'\n');
        if data.len() > 256 << 10 {
            return Err(err(413, "payload_too_large", "Process request too large"));
        }
        let failed = || err(502, "guest_failed", "Cannot start guest process");
        let mut child = b
            .command(&self.config)?
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| failed())?;
        let mut helper = Helper {
            input: child.stdin.take().unwrap(),
            output: BufReader::new(child.stdout.take().unwrap()),
            child,
            frame: Vec::new(),
        };
        let start = async {
            helper.input.write_all(&data).await?;
            helper.read().await
        };
        let pid = match timeout(Duration::from_secs(5), start).await {
            Ok(Ok(Event::Started(pid))) if pid > 1 => pid,
            Ok(Ok(Event::Failed)) => {
                return Err(err(
                    400,
                    "exec_failed",
                    "Invalid program or working directory",
                ));
            }
            _ => return Err(failed()),
        };
        let (commands, rx) = mpsc::channel(4);
        let proc = Arc::new(Process {
            last_input: b.processes.1.clone(),
            handle: format!("p_{}", id()),
            pid,
            pty: launch.pty,
            cmd: launch.cmd,
            started_at: Utc::now().timestamp(),
            commands,
            record: watch::Sender::default(),
            sent: watch::Sender::new(u64::MAX),
            stop: b.token.child_token(),
        });
        {
            let mut rows = b.processes.0.lock().unwrap();
            if let Some(i) = evict {
                rows.remove(i);
            }
            rows.push_back(proc.clone());
        }
        self.lifecycle.spawn(helper.monitor(proc.clone(), rx));
        Ok(proc)
    }
}

#[test]
fn log_cursor_reports_only_the_missing_prefix() {
    let mut log = Log::default();
    log.append(&vec![1; LOG_BYTES + 12]);
    log.append(&[2, 3]);
    let mut offset = 4;
    assert_eq!(log.read(&mut offset, 1), (vec![1], 10));
    assert_eq!(offset, 15);
    offset = log.end - 3;
    assert_eq!(log.read(&mut offset, 2), (vec![1, 2], 0));
    assert_eq!(log.read(&mut offset, 2), (vec![3], 0));
    assert_eq!(log.read(&mut offset, 2), (Vec::new(), 0));
    assert_eq!(offset, log.end);
    assert_eq!(log.data.len(), LOG_BYTES);
}

#[cfg(test)]
mod tests {
    use super::*;

    // A shell script stands in for the guest helper.
    pub(super) fn attach(script: &str) -> Arc<Process> {
        let mut child = tokio::process::Command::new("/bin/sh")
            .args(["-c", script])
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let helper = Helper {
            input: child.stdin.take().unwrap(),
            output: BufReader::new(child.stdout.take().unwrap()),
            child,
            frame: Vec::new(),
        };
        let (commands, rx) = mpsc::channel(4);
        let proc = Arc::new(Process {
            last_input: Default::default(),
            handle: "p_test".into(),
            pid: 2,
            cmd: Vec::new(),
            pty: true,
            started_at: 1,
            record: Default::default(),
            sent: watch::Sender::new(u64::MAX),
            commands,
            stop: CancellationToken::new(),
        });
        tokio::spawn(helper.monitor(proc.clone(), rx));
        proc
    }

    #[tokio::test]
    async fn a_flood_of_tiny_events_yields_to_other_tasks() {
        let proc = attach(r#"exec yes '{"Data":{"stderr":false,"bytes":"AA=="}}'"#);
        let (mut seen, mut longest) = (0, 0);
        while seen < 200_000 {
            tokio::task::yield_now().await;
            let end = proc.record.borrow().stdout.end;
            longest = longest.max(end - seen);
            seen = end;
        }
        proc.stop.cancel();
        assert!(longest <= 1000, "handled {longest} events in one turn");
    }
}
