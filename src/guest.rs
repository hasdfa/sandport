mod exec;
mod files;
mod search;
mod session;
mod watch;

pub(crate) use exec::is_helper;
pub(crate) use session::{Sessions, serve_session};

use crate::{ApiError, Result, body_error, err, query, read_json, unsupported};
use axum::{
    body::{Bytes, HttpBody},
    extract::Request,
    http::{HeaderValue, StatusCode, header::CONTENT_TYPE},
    response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::STANDARD, write::EncoderStringWriter};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, value::RawValue};
use std::{
    collections::BTreeMap,
    io::{self, Write},
    ops::Range,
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
const JSON_LIMIT: usize = 2 << 20;
// A list of short strings takes up to 24 times its JSON size while it is parsed.
const JSON_COST: usize = 24;
// One permit of a memory budget.
const UNIT: usize = 64 << 10;
// Two sandboxes together stay below the smallest --guest-memory-mb.
const SANDBOX_MEMORY_MB: u32 = 192;

pub(crate) fn budget(mb: u32) -> Arc<Semaphore> {
    Arc::new(Semaphore::new(mb as usize * ((1 << 20) / UNIT)))
}

fn busy() -> ApiError {
    err(429, "rate_limited", "Too many concurrent guest operations")
}

// Each operation can hold a CLI process and whole files on the host, outside the sandbox's limits.
#[derive(Clone)]
pub(crate) struct Helpers {
    slots: Arc<Semaphore>,
    memory: Arc<Semaphore>,
}

impl Default for Helpers {
    fn default() -> Self {
        Self {
            slots: Arc::new(Semaphore::new(MAX_HELPERS)),
            memory: budget(SANDBOX_MEMORY_MB),
        }
    }
}

impl Helpers {
    pub(crate) fn hold(&self, server: &Arc<Semaphore>) -> Result<Held> {
        let none = |memory: &Arc<Semaphore>| {
            let permit = memory.clone().try_acquire_many_owned(0);
            permit.map_err(|_| busy())
        };
        Ok(Held {
            slot: None,
            memory: [none(&self.memory)?, none(server)?],
        })
    }

    pub(crate) async fn admit(&self, server: &Arc<Semaphore>) -> Result<Held> {
        let mut held = self.hold(server)?;
        match timeout(Duration::from_secs(30), self.slots.clone().acquire_owned()).await {
            Ok(Ok(slot)) => held.slot = Some(slot),
            _ => return Err(busy()),
        }
        Ok(held)
    }
}

/// An operation's slot and the memory reserved for it, in the sandbox's share and the server's budget.
#[derive(Debug)]
pub(crate) struct Held {
    slot: Option<OwnedSemaphorePermit>,
    memory: [OwnedSemaphorePermit; 2],
}

impl Held {
    // Waiting operations keep what they hold, so a long wait could be a deadlock.
    async fn resize(&mut self, bytes: usize) -> Result<()> {
        let units = bytes.div_ceil(UNIT).max(1);
        for permit in &mut self.memory {
            let held = permit.num_permits();
            if units <= held {
                drop(permit.split(held - units));
                continue;
            }
            let more = permit.semaphore().clone();
            let more = more.acquire_many_owned((units - held) as u32);
            match timeout(Duration::from_secs(5), more).await {
                Ok(Ok(more)) => permit.merge(more),
                _ => return Err(busy()),
            }
        }
        Ok(())
    }

    pub(crate) async fn json(&mut self, size: usize) -> Result<()> {
        self.resize(JSON_COST * size.min(JSON_LIMIT)).await
    }

    async fn reply(&mut self, op: &Operation, bytes: usize) -> Result<()> {
        self.resize(bytes).await.map_err(|e| match op.op.as_str() {
            "get" | "stat" | "list" | "find" | "grep" => e,
            // A 429 would invite the client to repeat a command that has already run.
            _ => err(
                502,
                "reply_refused",
                "The operation ran, but the server had no memory for its reply",
            ),
        })
    }

    // The reservation lasts until the client has received the data.
    fn into_bytes(self, data: Vec<u8>, range: Range<usize>) -> Bytes {
        struct Reserved(Vec<u8>, #[allow(dead_code)] Held);
        impl AsRef<[u8]> for Reserved {
            fn as_ref(&self) -> &[u8] {
                &self.0
            }
        }
        Bytes::from_owner(Reserved(data, self)).slice(range)
    }
}

// A chunked body has no announced size.
pub(crate) fn body_size(req: &Request) -> usize {
    let size = req.body().size_hint().upper().unwrap_or(u64::MAX);
    size.try_into().unwrap_or(usize::MAX)
}

// Parse straight into strings. An untagged enum first builds a tree of up to 75 times the size.
pub(crate) fn arguments(cmd: &RawValue) -> Result<Vec<String>> {
    if cmd.get().starts_with('"') {
        let script = serde_json::from_str(cmd.get())?;
        return Ok(vec!["/bin/sh".into(), "-c".into(), script]);
    }
    Ok(serde_json::from_str(cmd.get())?)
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
    #[serde(skip_serializing_if = "Option::is_none")]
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
struct Exec {
    cmd: Box<RawValue>,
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
    let cmd = arguments(&input.cmd)?;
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

pub async fn operation(req: Request, action: &str, held: &mut Held) -> Result<Operation> {
    if req.method() == "POST" {
        held.json(body_size(&req)).await?;
    }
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
        Some(encode(req, held).await?)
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

// Encode the body as it arrives, so that the server holds a single copy of the file.
async fn encode(req: Request, held: &mut Held) -> Result<String> {
    let too_large = || {
        err(
            413,
            "payload_too_large",
            "Maximum file size per request is 16 MiB",
        )
    };
    // Leave room for the rest of the request.
    let size = body_size(&req).min(FILE_LIMIT).div_ceil(3) * 4 + 4096;
    held.resize(size).await?;
    let mut data = EncoderStringWriter::from_consumer(String::with_capacity(size), &STANDARD);
    let mut body = req.into_body().into_data_stream();
    let mut len = 0;
    while let Some(chunk) = body.next().await {
        let chunk = chunk.map_err(|e| body_error(e, too_large()))?;
        len += chunk.len();
        if len > FILE_LIMIT {
            return Err(too_large());
        }
        data.write_all(&chunk)?;
    }
    Ok(data.into_inner())
}

// Build the request around the encoded file instead of copying it.
fn request_line(op: &mut Operation) -> Result<Vec<u8>> {
    let Some(mut data) = op.data.take() else {
        return Ok(serde_json::to_vec(op)?);
    };
    let mut head = serde_json::to_string(op)?;
    head.pop();
    head.push_str(r#","Data":""#);
    data.reserve_exact(head.len() + 2);
    data.insert_str(0, &head);
    data.push_str("\"}");
    Ok(data.into_bytes())
}

fn failed() -> ApiError {
    err(502, "guest_failed", "Guest helper failed")
}

// Called only by the copy of the binary running inside the sandbox.
pub fn serve() -> io::Result<()> {
    use std::io::{BufRead, BufWriter, Read};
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

fn response(op: &Operation, mut output: Vec<u8>, held: Held) -> Result<Response> {
    let reply: Reply<'_> = serde_json::from_slice(&output).map_err(|_| failed())?;
    let (status, total) = (reply.status, reply.total);
    if !(200..=599).contains(&status) {
        return Err(failed());
    }
    let file = op.op == "get" && status == 200;
    let text = if file {
        reply.data.ok_or_else(failed)?
    } else if shallow(reply.body.get()) {
        reply.body.get()
    } else {
        return Err(failed());
    };
    let start = text.as_ptr() as usize - output.as_ptr() as usize;
    let end = start + text.len();
    if !file {
        let status = StatusCode::from_u16(status).map_err(|_| failed())?;
        let body = held.into_bytes(output, start..end);
        return Ok((status, [(CONTENT_TYPE, "application/json")], body).into_response());
    }
    // Decode in place. Each block shrinks, so writing never reaches unread text.
    let mut len = 0;
    for from in (start..end).step_by(4096) {
        let mut block = [0; 3072];
        let n = STANDARD
            .decode_slice(&output[from..end.min(from + 4096)], &mut block)
            .map_err(|_| failed())?;
        output[len..len + n].copy_from_slice(&block[..n]);
        len += n;
    }
    if len > FILE_LIMIT || (op.limit != 0 && len as u64 > op.limit) {
        return Err(failed());
    }
    let eof = op.offset + len as u64 >= total;
    let mut res = held.into_bytes(output, 0..len).into_response();
    let headers = res.headers_mut();
    headers.insert("x-total-bytes", HeaderValue::from(total));
    headers.insert(
        "x-pt-eof",
        HeaderValue::from_static(if eof { "true" } else { "false" }),
    );
    Ok(res)
}

pub async fn run(
    mut cmd: Command,
    token: CancellationToken,
    mut op: Operation,
    session: Option<(Sessions, String)>,
    mut held: Held,
) -> Result<Response> {
    if token.is_cancelled() {
        return Err(err(409, "sandbox_not_running", "Operation canceled"));
    }
    let input = request_line(&mut op)?;
    // Only these fields matter for the reply. The arguments can be large.
    let op = Operation {
        op: op.op,
        offset: op.offset,
        limit: op.limit,
        timeout_ms: op.timeout_ms,
        ..Default::default()
    };
    if input.len() > WIRE_LIMIT {
        return Err(err(413, "payload_too_large", "Guest request too large"));
    }
    held.resize(input.capacity()).await?;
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
            result = sessions.request(&name, &op, &input, held) => result?,
        };
        match response {
            Ok(response) => return Ok(response),
            Err(unused) => held = unused,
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
    let mut stdout = child.stdout.take().ok_or_else(failed)?;
    if op.op == "watch" {
        return watch::stream((child, held), stdin, stdout, token, input, op.timeout_ms).await;
    }
    let sent = input.capacity();
    let write = async move { stdin.write_all(&input).await.map_err(|_| failed()) };
    let read = async {
        let mut output = Vec::new();
        loop {
            let len = output.len();
            if len == WIRE_LIMIT {
                return Err(failed());
            }
            if len == output.capacity() {
                let size = (len * 2).clamp(UNIT, WIRE_LIMIT);
                held.reply(&op, sent + size).await?;
                output.reserve_exact(size - len);
            }
            if stdout.read_buf(&mut output).await.map_err(|_| failed())? == 0 {
                return Ok(output);
            }
        }
    };
    let exit = async { child.wait().await.map_err(|_| failed()) };
    // Dropping the child also terminates it if the HTTP request is canceled.
    let (_, output, status) = tokio::select! {
        biased;
        _ = token.cancelled() => return Err(interrupted()),
        _ = tokio::time::sleep_until(deadline) => return Err(interrupted()),
        result = async { tokio::try_join!(write, read, exit) } => result?,
    };
    if !status.success() {
        return Err(failed());
    }
    held.resize(output.capacity()).await?;
    response(&op, output, held)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::{Body, to_bytes};

    fn held() -> Held {
        Helpers::default().hold(&budget(64)).unwrap()
    }

    fn request(method: &str, path: &str, body: impl Into<Body>) -> Request {
        Request::builder()
            .method(method)
            .uri(path)
            .body(body.into())
            .unwrap()
    }

    #[tokio::test]
    async fn command_and_file_protocol() {
        let mut held = held();
        let mut exec = operation(
            request("POST", "/", r#"{"cmd":"echo ok"}"#),
            "exec",
            &mut held,
        )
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
        let mut op = operation(file, "files/atomic", &mut held).await.unwrap();
        assert_eq!(op.op, "atomic");
        assert_eq!(op.mode, 0o10000);
        let wire: Operation = serde_json::from_slice(&request_line(&mut op).unwrap()).unwrap();
        assert_eq!(wire.path, "/workspace/a");
        assert_eq!(wire.data.unwrap(), "AP8B");
        for path in ["/?path=/", "/?path=/workspace/..", "/?path=."] {
            assert_eq!(
                operation(request("DELETE", path, ""), "files", &mut held)
                    .await
                    .unwrap_err()
                    .status,
                400
            );
        }
    }

    #[tokio::test]
    async fn range_reply_is_strict_binary() {
        let get = request("GET", "/?path=test&offset=2&limit=2", "");
        let op = operation(get, "files", &mut held()).await.unwrap();
        let output = br#"{"Status":200,"Body":null,"Data":"AP8=","Total":5}"#;
        let res = response(&op, output.to_vec(), held()).unwrap();
        assert_eq!(res.headers()["content-type"], "application/octet-stream");
        assert_eq!(res.headers()["x-total-bytes"], "5");
        assert_eq!(res.headers()["x-pt-eof"], "false");
        assert_eq!(
            to_bytes(res.into_body(), 2).await.unwrap().as_ref(),
            &[0, 255]
        );
        let bad = br#"{"Status":200,"Body":null,"Data":"bad!","Total":5}"#;
        assert_eq!(response(&op, bad.to_vec(), held()).unwrap_err().status, 502);
    }

    #[tokio::test]
    async fn lifecycle_cancels_running_helper() {
        let token = CancellationToken::new();
        let mut cmd = Command::new("/bin/sleep");
        cmd.arg("15");
        let task = tokio::spawn(run(cmd, token.clone(), Operation::default(), None, held()));
        tokio::time::sleep(Duration::from_millis(50)).await;
        token.cancel();
        let result = tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(result.unwrap_err().status, 504);
    }

    // Run an operation whose guest answers with 1 MiB of text.
    async fn answer(op: &str, held: Held) -> Result<Response> {
        let script = r#"cat >/dev/null
            printf '{"Status":200,"Total":0,"Data":null,"Body":"'
            head -c 1048576 /dev/zero | tr '\0' x
            printf '"}'"#;
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", script]);
        let op = Operation {
            op: op.into(),
            ..Default::default()
        };
        run(cmd, CancellationToken::new(), op, None, held).await
    }

    #[tokio::test]
    async fn a_reply_keeps_its_reservation_until_the_client_has_it() {
        let (sandbox, server) = (Helpers::default(), budget(512));
        let all = server.available_permits();
        let held = sandbox.admit(&server).await.unwrap();
        let mut body = answer("exec", held)
            .await
            .unwrap()
            .into_body()
            .into_data_stream();
        let sent = body.next().await.unwrap().unwrap();
        drop(body);
        assert_eq!(sent.len(), (1 << 20) + 2);
        // The buffer doubled to 2 MiB.
        assert_eq!(server.available_permits(), all - (2 << 20) / UNIT);
        assert_eq!(sandbox.slots.available_permits(), MAX_HELPERS - 1);
        drop(sent);
        assert_eq!(server.available_permits(), all);
        assert_eq!(sandbox.slots.available_permits(), MAX_HELPERS);
    }

    #[tokio::test]
    async fn a_refused_reply_looks_retryable_only_for_reads() {
        for (op, status) in [("list", 429), ("exec", 502)] {
            let server = budget(1);
            let held = Helpers::default().admit(&server).await.unwrap();
            assert_eq!(answer(op, held).await.unwrap_err().status, status);
            assert_eq!(server.available_permits(), (1 << 20) / UNIT);
        }
    }
}
