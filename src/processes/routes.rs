use super::{Control, Launch, MAX_INPUT, Process, Size};
use crate::{
    App, Result, err,
    guest::{arguments, body_size},
    query, read_json, unsupported,
};
use axum::{
    Json, RequestExt,
    extract::{Request, WebSocketUpgrade},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::Deserialize;
use serde_json::{
    Value, json,
    value::{RawValue, to_raw_value},
};
use std::{
    collections::{BTreeMap, HashMap},
    time::Duration,
};

pub(super) type Query = HashMap<String, String>;

pub(super) fn number(params: &Query, name: &str, default: u64, min: u64, max: u64) -> Result<u64> {
    let Some(s) = params.get(name) else {
        return Ok(default);
    };
    s.parse()
        .ok()
        .filter(|n| (min..=max).contains(n))
        .ok_or_else(|| err(400, "invalid_parameter", name))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Start {
    cmd: Box<RawValue>,
    cwd: Option<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    pty: bool,
    cols: Option<u16>,
    rows: Option<u16>,
    #[serde(default)]
    timeout_ms: u64,
}

impl Size {
    pub(super) fn valid(self) -> Result<Self> {
        if (1..=1000).contains(&self.cols) && (1..=1000).contains(&self.rows) {
            Ok(self)
        } else {
            Err(err(400, "invalid_size", "Use 1–1000 rows and columns"))
        }
    }
}

impl Start {
    fn launch(self) -> Result<Launch> {
        let cmd = arguments(&self.cmd)?;
        let cwd = self.cwd.unwrap_or_else(|| "/".into());
        if cmd.first().is_none_or(String::is_empty)
            || cmd.iter().any(|arg| arg.contains('\0'))
            || !cwd.starts_with('/')
            || cwd.contains('\0')
            || self.timeout_ms > 86_400_000
            || self.env.iter().any(|(key, value)| {
                key.is_empty() || key.contains(['=', '\0']) || value.contains('\0')
            })
        {
            return Err(err(400, "invalid_process", "Invalid process settings"));
        }
        let size = Size {
            cols: self.cols.unwrap_or(80),
            rows: self.rows.unwrap_or(24),
        }
        .valid()?;
        Ok(Launch {
            cmd,
            cwd,
            env: self.env,
            env_delta: BTreeMap::new(),
            pty: self.pty,
            size,
            timeout_ms: self.timeout_ms,
        })
    }
}

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct Input {
    data: String,
    encoding: Option<String>,
    close: bool,
}

#[derive(Deserialize)]
struct Signal {
    signal: Box<RawValue>,
    group: Option<bool>,
}

fn signal_number(signal: &RawValue) -> Result<i32> {
    const NAMES: &[&str] = &[
        "HUP", "INT", "QUIT", "ILL", "TRAP", "ABRT", "BUS", "FPE", "KILL", "USR1", "SEGV", "USR2",
        "PIPE", "ALRM", "TERM", "STKFLT", "CHLD", "CONT", "STOP", "TSTP", "TTIN", "TTOU", "URG",
        "XCPU", "XFSZ", "VTALRM", "PROF", "WINCH", "IO", "PWR", "SYS",
    ];
    let unknown = || err(400, "invalid_signal", "Unknown signal");
    // No name is longer than this, and a large value would take many times its size.
    if signal.get().len() > 16 {
        return Err(unknown());
    }
    let value: Value = serde_json::from_str(signal.get())?;
    if let Some(n @ 1..=64) = value.as_u64() {
        return Ok(n as i32);
    }
    if let Some(s) = value.as_str() {
        let s = s.to_ascii_uppercase();
        if let Some(n) = NAMES
            .iter()
            .position(|&x| x == s.strip_prefix("SIG").unwrap_or(&s))
        {
            return Ok(n as i32 + 1);
        }
    }
    Err(unknown())
}

impl Process {
    pub(super) async fn stdin(&self, bytes: &[u8], close: bool) -> Result<()> {
        if bytes.len() > MAX_INPUT {
            return Err(err(413, "payload_too_large", "Maximum input is 64 KiB"));
        }
        self.control(Control::Stdin {
            data: STANDARD.encode(bytes),
            close,
        })
        .await
    }

    async fn action(&self, req: Request, path: &[&str], q: Query) -> Result<Response> {
        let v = match (req.method().as_str(), path) {
            ("GET", []) => {
                let ms = number(&q, "wait_ms", 0, 0, 55_000)?;
                if ms > 0 {
                    let mut rx = self.record.subscribe();
                    let _ = tokio::time::timeout(
                        Duration::from_millis(ms),
                        rx.wait_for(|r| !r.running()),
                    )
                    .await;
                }
                let mut v = self.info();
                if q.contains_key("wait_ms") {
                    v["wait_timed_out"] = v["running"].clone();
                }
                v
            }
            ("GET", ["logs"]) => self.logs(q)?,
            ("GET", ["stream"]) => return self.stream(q),
            ("DELETE", []) => {
                if self.record.borrow().running() {
                    self.control(Control::Signal {
                        number: libc::SIGKILL,
                        group: true,
                    })
                    .await?;
                }
                json!({"ok":true,"handle":self.handle})
            }
            ("POST", ["stdin"]) => {
                let input: Input = read_json(req, false).await?;
                let invalid = || err(400, "invalid_input", "Expected utf8 or base64");
                let bytes = match input.encoding.as_deref().unwrap_or("utf8") {
                    "base64" => STANDARD.decode(input.data).map_err(|_| invalid())?,
                    "utf8" => input.data.into_bytes(),
                    _ => return Err(invalid()),
                };
                self.stdin(&bytes, input.close).await?;
                json!({"written":bytes.len(),"closed":input.close})
            }
            ("POST", ["signal"]) => {
                let input: Signal = read_json(req, false).await?;
                let number = signal_number(&input.signal)?;
                self.control(Control::Signal {
                    number,
                    group: input.group.unwrap_or(true),
                })
                .await?;
                json!({"ok":true,"signal":number})
            }
            ("POST", ["resize"]) => {
                if !self.pty {
                    return Err(err(409, "not_a_pty", "Process has no PTY"));
                }
                let size = read_json::<Size>(req, false).await?.valid()?;
                self.control(Control::Resize(size)).await?;
                json!({"ok":true,"rows":size.rows,"cols":size.cols})
            }
            _ => return Err(unsupported()),
        };
        Ok(Json(v).into_response())
    }
}

impl App {
    pub async fn process_route(&self, req: Request, sid: &str, rest: &[&str]) -> Result<Response> {
        let q = query(&req);
        // Kept until the request has been handled.
        let mut held = self.helpers(sid).await?.hold(&self.guest_memory)?;
        if req.method() == "POST" {
            held.json(body_size(&req)).await?;
        }
        let (start, socket) = match (req.method().as_str(), rest) {
            ("POST", ["processes"]) => (read_json::<Start>(req, false).await?, None),
            ("GET", ["terminal"]) => {
                let ws = req
                    .extract::<WebSocketUpgrade, _>()
                    .await
                    .map_err(|_| err(400, "invalid_upgrade", "Expected a WebSocket upgrade"))?;
                (
                    Start {
                        cmd: to_raw_value(&[q.get("shell").map_or("/bin/sh", |s| s), "-i"])?,
                        cwd: Some(q.get("cwd").cloned().unwrap_or_else(|| "/workspace".into())),
                        env: BTreeMap::new(),
                        pty: true,
                        timeout_ms: 0,
                        cols: Some(number(&q, "cols", 80, 1, 1000)? as u16),
                        rows: Some(number(&q, "rows", 24, 1, 1000)? as u16),
                    },
                    Some(ws),
                )
            }
            (_, ["processes", path @ ..]) => {
                let (lease, b) = self.checkout(sid).await?;
                if b.state != "running" || b.token.is_cancelled() {
                    return Err(err(409, "sandbox_not_running", "Sandbox not running"));
                }
                let Some((&handle, action)) = path.split_first() else {
                    if req.method() != "GET" {
                        return Err(unsupported());
                    }
                    let rows = b
                        .processes
                        .0
                        .lock()
                        .unwrap()
                        .iter()
                        .map(|p| p.info())
                        .collect::<Vec<_>>();
                    return Ok(Json(json!({"procs":rows})).into_response());
                };
                let p = b
                    .processes
                    .0
                    .lock()
                    .unwrap()
                    .iter()
                    .find(|p| p.handle == handle)
                    .cloned()
                    .ok_or_else(|| err(404, "process_not_found", "No such process"))?;
                drop(lease);
                return p.action(req, action, q).await;
            }
            _ => return Err(unsupported()),
        };
        let launch = start.launch()?;
        let b = {
            let (_lease, mut b) = self.checkout(sid).await?;
            self.access(&mut b, false).await?;
            b
        };
        let p = self.launch(&b, launch).await?;
        if let Some(ws) = socket {
            p.sent.send_replace(0);
            let guard = p.stop.clone().drop_guard();
            return Ok(ws
                .max_message_size(MAX_INPUT)
                .max_frame_size(MAX_INPUT)
                .on_upgrade(move |socket| async move {
                    let _guard = guard;
                    p.terminal(socket).await;
                }));
        }
        Ok((
            StatusCode::CREATED,
            Json(json!({"handle":p.handle,"pid":p.pid,"pty":p.pty})),
        )
            .into_response())
    }
}
