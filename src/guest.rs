mod exec;
mod files;
mod search;
mod session;
mod watch;

pub(crate) use exec::is_helper;
pub(crate) use session::{Sessions, serve_session};

use crate::{ApiError, Result, err, query, read_json, unsupported};
use axum::{
    Json,
    body::to_bytes,
    extract::Request,
    http::{HeaderValue, StatusCode},
    response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use serde_json::{Value, value::RawValue};
use std::{
    collections::BTreeMap,
    io,
    path::{Component, Path},
    process::Stdio,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
    sync::{OwnedSemaphorePermit, Semaphore},
    time::timeout,
};
use tokio_util::sync::CancellationToken;

const FILE_LIMIT: usize = 16 << 20;
const WIRE_LIMIT: usize = 24 << 20;
const MAX_HELPERS: usize = 32;

// Each operation can hold a CLI process and whole files on the host, outside the sandbox's limits.
#[derive(Clone)]
pub(crate) struct Helpers(Arc<Semaphore>);

impl Default for Helpers {
    fn default() -> Self {
        Self(Arc::new(Semaphore::new(MAX_HELPERS)))
    }
}

impl Helpers {
    pub(crate) async fn admit(&self) -> Result<OwnedSemaphorePermit> {
        match timeout(Duration::from_secs(30), self.0.clone().acquire_owned()).await {
            Ok(Ok(permit)) => Ok(permit),
            _ => Err(err(
                429,
                "rate_limited",
                "Too many concurrent guest operations",
            )),
        }
    }
}

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct Operation {
    op: String,
    cmd: Vec<String>,
    #[serde(default)]
    env_delta: BTreeMap<String, Option<String>>,
    #[serde(rename = "TimeoutMS")]
    timeout_ms: u64,
    path: String,
    mode: u16,
    recurse: bool,
    data: Option<String>,
    offset: u64,
    limit: u64,
    #[serde(default)]
    pattern: String,
    #[serde(default)]
    replace: String,
    #[serde(default)]
    glob: String,
    #[serde(default)]
    interval_ms: u64,
}

impl Operation {
    pub fn apply_env(&mut self, delta: &BTreeMap<String, Option<String>>) {
        if self.op == "exec" && !delta.is_empty() {
            // Older bind-mounted helpers must reject the command instead of ignoring EnvDelta.
            self.op = "exec_env".into();
            self.env_delta.clone_from(delta);
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Arguments {
    Script(String),
    Argv(Vec<String>),
}

#[derive(Deserialize)]
struct Exec {
    cmd: Arguments,
    #[serde(default)]
    timeout_ms: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Reply<'a> {
    status: u16,
    // The guest controls this text. Parsing it into a Value can take 90 times its size in memory.
    #[serde(borrow)]
    body: &'a RawValue,
    #[serde(borrow)]
    data: Option<&'a str>,
    total: u64,
}

async fn execute(req: Request) -> Result<Operation> {
    let input: Exec = read_json(req, false).await?;
    let cmd = match input.cmd {
        Arguments::Script(script) => vec!["/bin/sh".into(), "-c".into(), script],
        Arguments::Argv(args) => args,
    };
    if cmd.first().is_none_or(String::is_empty) || cmd.iter().any(|arg| arg.contains('\0')) {
        return Err(err(
            400,
            "invalid_command",
            "Expected a command string or argv",
        ));
    }
    let timeout_ms = match input.timeout_ms {
        0 => 30_000,
        100..=300_000 => input.timeout_ms as u64,
        _ => return Err(err(400, "invalid_timeout", "Use 100–300000 ms")),
    };
    Ok(Operation {
        op: "exec".into(),
        cmd,
        timeout_ms,
        ..Default::default()
    })
}

fn is_root(path: &str) -> bool {
    let mut depth = 0usize;
    for component in Path::new(path).components() {
        match component {
            Component::Normal(_) => depth += 1,
            Component::ParentDir => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    depth == 0
}

pub async fn operation(req: Request, action: &str) -> Result<Operation> {
    let op = match (req.method().as_str(), action) {
        ("POST", "exec") => return execute(req).await,
        ("GET", "files") => "get",
        ("GET", "files/stat") => "stat",
        ("GET", "files/list") => "list",
        ("GET", "files/find" | "files/grep" | "files/watch") => {
            return search::operation(req, &action["files/".len()..]);
        }
        ("POST", "files/replace") => return search::replace_operation(req).await,
        ("POST", "files/mkdir") => "mkdir",
        ("PUT", "files") => "put",
        ("PUT", "files/atomic") => "atomic",
        ("DELETE", "files") => "delete",
        _ => return Err(unsupported()),
    };
    let mut q = query(&req);
    let path = q.remove("path").unwrap_or_default();
    if op == "delete" && is_root(&path) {
        return Err(err(400, "invalid_path", "Cannot remove the guest root"));
    }
    let mode = if let Some(raw) = q.get("mode") {
        if !(1..=4).contains(&raw.len()) || !raw.bytes().all(|b| matches!(b, b'0'..=b'7')) {
            return Err(err(400, "invalid_mode", "Expected octal permissions"));
        }
        // The helper uses bit 12 to distinguish an explicit mode of 0000 from omission.
        u16::from_str_radix(raw, 8).unwrap() | 0o10000
    } else {
        0
    };
    let range = |name| -> Result<u64> {
        let Some(raw) = q.get(name) else { return Ok(0) };
        raw.parse()
            .ok()
            .filter(|n: &u64| *n <= i64::MAX as u64 && raw.bytes().all(|b| b.is_ascii_digit()))
            .ok_or_else(|| err(400, "invalid_range", "Invalid file range"))
    };
    let offset = range("offset")?;
    let limit = range("limit")?;
    let recurse = matches!(q.get("recurse").map(String::as_str), Some("1" | "true"));
    let data = if matches!(op, "put" | "atomic") {
        let bytes = to_bytes(req.into_body(), FILE_LIMIT).await.map_err(|_| {
            err(
                413,
                "payload_too_large",
                "Maximum file size per request is 16 MiB",
            )
        })?;
        Some(STANDARD.encode(bytes))
    } else {
        None
    };
    Ok(Operation {
        op: op.into(),
        path,
        mode,
        recurse,
        data,
        offset,
        limit,
        ..Default::default()
    })
}

fn failed() -> ApiError {
    err(502, "guest_failed", "Guest helper failed")
}

// Called only by the copy of the binary running inside the sandbox.
pub fn serve() -> io::Result<()> {
    use std::io::{BufRead, BufWriter, Read, Write};
    if io::stdin().lock().fill_buf()?.first() == Some(&0) {
        io::stdin().lock().consume(1);
        return crate::processes::serve();
    }
    let mut input = Vec::new();
    io::stdin()
        .lock()
        .take(WIRE_LIMIT as u64 + 1)
        .read_until(b'\n', &mut input)?;
    if input.len() > WIRE_LIMIT {
        return Err(io::Error::other("Guest request too large"));
    }
    let op: Operation = serde_json::from_slice(&input)?;
    drop(input);
    if op.op == "watch" {
        return watch::serve(&op);
    }
    let reply = reply(&op)?;
    let mut out = BufWriter::new(io::stdout().lock());
    serde_json::to_writer(&mut out, &reply)?;
    out.flush()
}

fn reply(op: &Operation) -> io::Result<Value> {
    let result = match op.op.as_str() {
        "exec" | "exec_env" => tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(exec::run(op)),
        "find" | "grep" | "replace" => search::run(op),
        _ => files::run(op),
    };
    Ok(result.unwrap_or_else(|e| {
        serde_json::json!({
            "Status":e.status, "Body":{"code":e.code,"error":e.message}, "Data":null, "Total":0
        })
    }))
}

// A client may parse the reply recursively. Allow what serde_json's own limit of 128 allows here.
fn shallow(json: &str) -> bool {
    let (mut depth, mut quoted, mut escaped) = (0, false, false);
    for byte in json.bytes() {
        match byte {
            _ if escaped => escaped = false,
            b'\\' if quoted => escaped = true,
            b'"' => quoted = !quoted,
            b'[' | b'{' if !quoted => depth += 1,
            b']' | b'}' if !quoted => depth -= 1,
            _ => {}
        }
        if depth > 126 {
            return false;
        }
    }
    true
}

fn response(op: &Operation, output: &[u8]) -> Result<Response> {
    let reply: Reply<'_> = serde_json::from_slice(output).map_err(|_| failed())?;
    if !(200..=599).contains(&reply.status) {
        return Err(failed());
    }
    if op.op == "get" && reply.status == 200 {
        let encoded = reply.data.ok_or_else(failed)?;
        let bytes = STANDARD.decode(encoded).map_err(|_| failed())?;
        let len = bytes.len() as u64;
        if bytes.len() > FILE_LIMIT || (op.limit != 0 && len > op.limit) {
            return Err(failed());
        }
        let eof = op.offset + len >= reply.total;
        let mut res = bytes.into_response();
        let headers = res.headers_mut();
        headers.insert("x-total-bytes", HeaderValue::from(reply.total));
        headers.insert(
            "x-pt-eof",
            HeaderValue::from_static(if eof { "true" } else { "false" }),
        );
        return Ok(res);
    }
    if !shallow(reply.body.get()) {
        return Err(failed());
    }
    let status = StatusCode::from_u16(reply.status).map_err(|_| failed())?;
    Ok((status, Json(reply.body)).into_response())
}

pub async fn run(
    mut cmd: Command,
    token: CancellationToken,
    mut op: Operation,
    session: Option<(Sessions, String)>,
    permit: OwnedSemaphorePermit,
) -> Result<Response> {
    if token.is_cancelled() {
        return Err(err(409, "sandbox_not_running", "Operation canceled"));
    }
    let input = serde_json::to_vec(&op)?;
    op.data = None;
    if input.len() > WIRE_LIMIT {
        return Err(err(413, "payload_too_large", "Guest request too large"));
    }
    let deadline =
        tokio::time::Instant::now() + Duration::from_millis(op.timeout_ms.max(30_000) + 5000);
    let interrupted = || err(504, "timeout", "Guest operation did not complete");
    if op.op != "watch"
        && let Some((sessions, name)) = session
    {
        let response = tokio::select! {
            biased;
            _ = token.cancelled() => return Err(interrupted()),
            _ = tokio::time::sleep_until(deadline) => return Err(interrupted()),
            result = sessions.request(&name, &op, &input) => result?,
        };
        if let Some(response) = response {
            return Ok(response);
        }
    }
    let mut child = cmd
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| err(503, "unavailable", "Cannot start guest helper"))?;
    let mut stdin = child.stdin.take().ok_or_else(failed)?;
    let stdout = child.stdout.take().ok_or_else(failed)?;
    if op.op == "watch" {
        return watch::stream((child, permit), stdin, stdout, token, input, op.timeout_ms).await;
    }
    let mut output = Vec::new();
    let write = async move { stdin.write_all(&input).await };
    let read = async {
        let n = stdout
            .take(WIRE_LIMIT as u64)
            .read_to_end(&mut output)
            .await?;
        if n == WIRE_LIMIT {
            return Err(io::Error::other("Guest reply too large"));
        }
        Ok(())
    };
    // Dropping the child also terminates it if the HTTP request is canceled.
    let status = tokio::select! {
        biased;
        _ = token.cancelled() => return Err(interrupted()),
        _ = tokio::time::sleep_until(deadline) => return Err(interrupted()),
        result = async { tokio::try_join!(write, read, child.wait()) } => result.map_err(|_| failed())?.2,
    };
    if !status.success() {
        return Err(failed());
    }
    response(&op, &output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;

    fn request(method: &str, path: &str, body: impl Into<Body>) -> Request {
        Request::builder()
            .method(method)
            .uri(path)
            .body(body.into())
            .unwrap()
    }

    #[tokio::test]
    async fn command_and_file_protocol() {
        let mut exec = operation(request("POST", "/", r#"{"cmd":"echo ok"}"#), "exec")
            .await
            .unwrap();
        let wire = serde_json::to_value(&exec).unwrap();
        assert_eq!(wire["TimeoutMS"], 30_000);
        assert_eq!(wire["Cmd"], serde_json::json!(["/bin/sh", "-c", "echo ok"]));
        assert_eq!(wire["Op"], "exec");
        exec.apply_env(&BTreeMap::from([("REMOVE".into(), None)]));
        let wire = serde_json::to_value(&exec).unwrap();
        assert_eq!(wire["Op"], "exec_env");
        assert_eq!(wire["EnvDelta"], serde_json::json!({"REMOVE": null}));
        let file = request("PUT", "/?path=/workspace/a&mode=0000", vec![0, 255, 1]);
        let op = operation(file, "files/atomic").await.unwrap();
        assert_eq!(op.op, "atomic");
        assert_eq!(op.mode, 0o10000);
        assert_eq!(op.data.unwrap(), "AP8B");
        for path in ["/?path=/", "/?path=/workspace/..", "/?path=."] {
            assert_eq!(
                operation(request("DELETE", path, ""), "files")
                    .await
                    .unwrap_err()
                    .status,
                400
            );
        }
    }

    #[tokio::test]
    async fn range_reply_is_strict_binary() {
        let op = operation(request("GET", "/?path=test&offset=2&limit=2", ""), "files")
            .await
            .unwrap();
        let output = br#"{"Status":200,"Body":null,"Data":"AP8=","Total":5}"#;
        let res = response(&op, output).unwrap();
        assert_eq!(res.headers()["content-type"], "application/octet-stream");
        assert_eq!(res.headers()["x-total-bytes"], "5");
        assert_eq!(res.headers()["x-pt-eof"], "false");
        assert_eq!(
            to_bytes(res.into_body(), 2).await.unwrap().as_ref(),
            &[0, 255]
        );
        let bad = br#"{"Status":200,"Body":null,"Data":"bad!","Total":5}"#;
        assert_eq!(response(&op, bad).unwrap_err().status, 502);
    }

    #[tokio::test]
    async fn lifecycle_cancels_running_helper() {
        let token = CancellationToken::new();
        let mut cmd = Command::new("/bin/sleep");
        cmd.arg("15");
        let task = tokio::spawn(run(
            cmd,
            token.clone(),
            Operation::default(),
            None,
            Helpers::default().admit().await.unwrap(),
        ));
        tokio::time::sleep(Duration::from_millis(50)).await;
        token.cancel();
        let result = tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(result.unwrap_err().status, 504);
    }
}
