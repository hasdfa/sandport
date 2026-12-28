use super::{
    Control, Process, Record, Size,
    routes::{Query, number},
};
use crate::{Result, err};
use axum::{
    body::Bytes,
    extract::ws::{Message, WebSocket},
    response::{
        IntoResponse, Response, Sse,
        sse::{Event, KeepAlive},
    },
};
use base64::{Engine, engine::general_purpose::STANDARD};
use futures_util::{SinkExt, StreamExt, stream};
use serde_json::{Value, json};
use std::{convert::Infallible, time::Duration};
use tokio::{
    sync::watch,
    time::{Instant, timeout, timeout_at},
};

const CHUNK: usize = 64 << 10;
// A full socket buffer frees space in steps of several MiB, which take a slow client many seconds.
const SLOW_CLIENT: Duration = Duration::from_secs(30);
const PING: Duration = Duration::from_millis(if cfg!(test) { 200 } else { 30_000 });
const PONG: Duration = Duration::from_millis(if cfg!(test) { 2000 } else { 60_000 });

struct Cursor {
    stdout: u64,
    stderr: u64,
    base64: bool,
}

impl Cursor {
    fn new(q: &Query) -> Result<Self> {
        Ok(Self {
            stdout: number(q, "stdout_offset", 0, 0, i64::MAX as u64)?,
            stderr: number(q, "stderr_offset", 0, 0, i64::MAX as u64)?,
            base64: match q.get("encoding").map(String::as_str) {
                Some("base64") => true,
                None | Some("utf8") => false,
                _ => return Err(err(400, "invalid_encoding", "Expected utf8 or base64")),
            },
        })
    }

    fn encode(&self, bytes: &[u8]) -> String {
        if self.base64 {
            STANDARD.encode(bytes)
        } else {
            String::from_utf8_lossy(bytes).into_owned()
        }
    }

    fn offsets(&self, mut v: Value) -> Value {
        v["stdout_offset"] = self.stdout.into();
        v["stderr_offset"] = self.stderr.into();
        v
    }
}

struct Stream {
    rx: watch::Receiver<Record>,
    cursor: Cursor,
    stderr_first: bool,
    deadline: Instant,
}

impl Stream {
    async fn next(&mut self) -> (&'static str, Value) {
        while Instant::now() < self.deadline {
            {
                let r = self.rx.borrow_and_update();
                for stderr in [self.stderr_first, !self.stderr_first] {
                    let (name, log, offset) = if stderr {
                        ("stderr", &r.stderr, &mut self.cursor.stderr)
                    } else {
                        ("stdout", &r.stdout, &mut self.cursor.stdout)
                    };
                    let (bytes, dropped) = log.read(offset, CHUNK);
                    if !bytes.is_empty() {
                        self.stderr_first = !stderr;
                        let offset = *offset;
                        return (
                            name,
                            json!({"data":self.cursor.encode(&bytes),"offset":offset,"dropped":dropped}),
                        );
                    }
                }
                if !r.running() {
                    return ("exit", self.cursor.offsets(r.status()));
                }
            }
            if !matches!(
                timeout_at(self.deadline, self.rx.changed()).await,
                Ok(Ok(()))
            ) {
                break;
            }
        }
        ("end", self.cursor.offsets(json!({})))
    }
}

impl Process {
    pub(super) fn logs(&self, q: Query) -> Result<Value> {
        let mut cursor = Cursor::new(&q)?;
        let limit = number(&q, "limit", CHUNK as u64, 1, 4 << 20)? as usize;
        let (out, out_gap, errors, err_gap, status) = {
            let r = self.record.borrow();
            let (out, out_gap) = r.stdout.read(&mut cursor.stdout, limit);
            let (errors, err_gap) = r.stderr.read(&mut cursor.stderr, limit);
            (out, out_gap, errors, err_gap, r.status())
        };
        let mut v = cursor.offsets(status);
        v["handle"] = self.handle.clone().into();
        v["drained"] = (v["running"] == false).into();
        v["stdout"] = cursor.encode(&out).into();
        v["stderr"] = cursor.encode(&errors).into();
        v["stdout_dropped"] = out_gap.into();
        v["stderr_dropped"] = err_gap.into();
        v["encoding"] = if cursor.base64 { "base64" } else { "utf8" }.into();
        Ok(v)
    }

    pub(super) fn stream(&self, q: Query) -> Result<Response> {
        let seconds = number(&q, "max_seconds", 1800, 5, 1800)?;
        let stream = Stream {
            rx: self.record.subscribe(),
            cursor: Cursor::new(&q)?,
            stderr_first: false,
            deadline: Instant::now() + Duration::from_secs(seconds),
        };
        let events = stream::unfold(Some(stream), |state| async move {
            let mut s = state?;
            let (name, data) = s.next().await;
            let event = Event::default().event(name).data(data.to_string());
            Some((
                Ok::<_, Infallible>(event),
                matches!(name, "stdout" | "stderr").then_some(s),
            ))
        });
        Ok(Sse::new(events)
            .keep_alive(KeepAlive::default())
            .into_response())
    }

    pub(super) async fn terminal(&self, socket: WebSocket) {
        let (mut writer, mut reader) = socket.split();
        let input = |bytes: &[u8]| Control::Stdin {
            data: STANDARD.encode(bytes),
            close: false,
        };
        let heard = watch::Sender::new(Instant::now());
        let receive = async {
            while let Some(Ok(msg)) = reader.next().await {
                heard.send_replace(Instant::now());
                let action = match msg {
                    Message::Binary(bytes) => input(&bytes),
                    Message::Text(text) => {
                        if let Ok(v) = serde_json::from_str::<Value>(&text)
                            && v["type"] == "resize"
                        {
                            let Ok(size) = serde_json::from_value::<Size>(v) else {
                                break;
                            };
                            if size.valid().is_err() {
                                break;
                            }
                            Control::Resize(size)
                        } else {
                            input(text.as_bytes())
                        }
                    }
                    Message::Ping(_) | Message::Pong(_) => continue,
                    Message::Close(_) => break,
                };
                // The reply arrives behind queued output, which a slow client can hold up.
                // After an exit only the remaining output matters.
                if self.deliver(action, SLOW_CLIENT).await.is_err()
                    && self.record.borrow().running()
                {
                    break;
                }
            }
        };
        let send = async {
            let mut rx = self.record.subscribe();
            let mut offset = 0;
            let mut pinged = *heard.borrow();
            loop {
                let ((bytes, dropped), running) = {
                    let r = rx.borrow_and_update();
                    (r.stdout.read(&mut offset, CHUNK), r.running())
                };
                if dropped != 0 {
                    break;
                }
                let message = if !bytes.is_empty() {
                    Message::Binary(bytes.into())
                } else if !running {
                    break;
                } else {
                    let answered = *heard.borrow() >= pinged;
                    let wait = if answered { PING } else { PONG };
                    match timeout_at(pinged + wait, rx.changed()).await {
                        Ok(Ok(())) => continue,
                        // A vanished client would otherwise keep its shell for many minutes.
                        Err(_) if *heard.borrow() >= pinged => {
                            pinged = Instant::now();
                            Message::Ping(Bytes::new())
                        }
                        _ => break,
                    }
                };
                let send = writer.send(message);
                if !matches!(timeout(SLOW_CLIENT, send).await, Ok(Ok(()))) {
                    break;
                }
                self.sent.send_replace(offset);
                tokio::task::yield_now().await;
            }
        };
        tokio::select! { _ = send => (), _ = receive => () }
        self.stop.cancel();
        // Closing with unread input resets the connection, and the client loses its last output.
        let close = async {
            if writer.send(Message::Close(None)).await.is_ok() {
                while let Some(Ok(_)) = reader.next().await {}
            }
        };
        let _ = timeout(SLOW_CLIENT, close).await;
    }
}

#[tokio::test]
async fn stream_replays_offsets_then_observes_live_exit() {
    let (tx, rx) = watch::channel(Record::default());
    let mut s = Stream {
        rx,
        cursor: Cursor {
            stdout: 3,
            stderr: 0,
            base64: true,
        },
        stderr_first: false,
        deadline: Instant::now() + Duration::from_secs(2),
    };
    tx.send_modify(|r| r.stdout.append(b"oldnew"));
    let (event, v) = s.next().await;
    assert_eq!(event, "stdout");
    assert_eq!(v, json!({"data":"bmV3","offset":6,"dropped":0}));
    tokio::spawn(async move {
        tx.send_modify(|r| {
            r.stderr.append(&[255]);
            r.exited_at = 1;
            r.exit_code = 7;
        });
    });
    let (event, v) = s.next().await;
    assert_eq!(event, "stderr");
    assert_eq!(v["data"], "/w==");
    let (event, v) = s.next().await;
    assert_eq!(event, "exit");
    assert_eq!(v["exit_code"], 7);
    assert_eq!(v["stdout_offset"], 6);
    assert_eq!(v["stderr_offset"], 1);
}

#[cfg(test)]
mod terminal_tests {
    use super::*;
    use crate::processes::tests::attach;
    use axum::{Router, extract::WebSocketUpgrade, routing::get};
    use std::sync::Arc;
    use tokio::net::{TcpListener, TcpSocket, TcpStream};
    use tokio_tungstenite::{WebSocketStream, client_async, tungstenite::Message as Frame};

    async fn connect(proc: Arc<Process>) -> WebSocketStream<TcpStream> {
        proc.sent.send_replace(0);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new().route(
            "/",
            get(move |ws: WebSocketUpgrade| async move {
                ws.on_upgrade(move |socket| async move { proc.terminal(socket).await })
            }),
        );
        tokio::spawn(async move { axum::serve(listener, app).await });
        let socket = TcpSocket::new_v4().unwrap();
        socket.set_recv_buffer_size(4096).unwrap();
        let stream = socket.connect(address).await.unwrap();
        client_async(format!("ws://{address}/"), stream)
            .await
            .unwrap()
            .0
    }

    #[tokio::test]
    async fn output_faster_than_the_client_reaches_it_complete() {
        // 1000 events of 8 KiB, far more than the retained log and the socket buffers.
        let data = STANDARD.encode([b'x'; 8192]);
        let script = format!(
            r#"yes '{{"Data":{{"stderr":false,"bytes":"{data}"}}}}' | head -n 1000
            echo '{{"Exit":{{"code":0,"signal":null,"timed_out":false}}}}'"#
        );
        let mut socket = connect(attach(&script)).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let mut received = 0;
        while let Some(Ok(frame)) = socket.next().await {
            if let Frame::Binary(bytes) = frame {
                received += bytes.len();
            }
        }
        assert_eq!(received, 1000 * 8192);
    }

    #[tokio::test]
    async fn late_input_does_not_cut_off_the_last_output() {
        let data = STANDARD.encode([b'x'; 8192]);
        let script = format!(
            r#"yes '{{"Data":{{"stderr":false,"bytes":"{data}"}}}}' | head -n 12
            echo '{{"Exit":{{"code":0,"signal":null,"timed_out":false}}}}'"#
        );
        let mut socket = connect(attach(&script)).await;
        // The process has exited, and most of its output still waits for this client.
        for _ in 0..2 {
            tokio::time::sleep(Duration::from_millis(300)).await;
            socket.send(Frame::Text("late".into())).await.unwrap();
        }
        let (mut received, mut closed) = (0, false);
        while let Some(Ok(frame)) = socket.next().await {
            match frame {
                Frame::Binary(bytes) => received += bytes.len(),
                Frame::Close(_) => closed = true,
                _ => {}
            }
        }
        assert_eq!((received, closed), (12 * 8192, true));
    }

    #[tokio::test]
    async fn an_idle_terminal_stays_open_only_while_its_client_answers() {
        let mut live = connect(attach("exec sleep 60")).await;
        let mut vanished = connect(attach("exec sleep 60")).await;
        // Reading answers pings. The second client does not read until its time is up.
        let mut pings = 0;
        let read = async {
            while let Some(Ok(frame)) = live.next().await {
                assert!(matches!(frame, Frame::Ping(_)), "{frame:?}");
                pings += 1;
            }
        };
        assert!(timeout(Duration::from_secs(4), read).await.is_err());
        assert!(pings > 1);
        assert!(matches!(vanished.next().await, Some(Ok(Frame::Ping(_)))));
        let end = timeout(Duration::from_secs(1), vanished.next()).await;
        assert!(matches!(end, Ok(Some(Ok(Frame::Close(_))))), "{end:?}");
    }
}
