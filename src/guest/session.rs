use super::{Held, Operation, WIRE_LIMIT, failed, reply, response};
use crate::{Result, backend::http};
use axum::response::Response;
use std::{
    io::{self, BufRead, Write},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::Mutex,
    time::timeout,
};

const IDLE: Duration = Duration::from_secs(30);
const VERSION: u8 = 1;

#[derive(Clone, Default)]
pub(crate) struct Sessions(Arc<Mutex<Option<Session>>>);

trait Socket: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Socket for T {}

struct Session {
    stream: Box<dyn Socket>,
    remaining: usize,
    last_used: Instant,
}

impl Sessions {
    pub(crate) async fn prewarm(&self, target: &str) -> Result<()> {
        let mut slot = self.0.lock().await;
        if slot.is_none() {
            let mut session = Session::start(target).await?;
            if !session.ready().await {
                return Err(failed());
            }
            // Zero-length requests complete the handshake without running a guest operation.
            session.stream.write_u32(0).await.map_err(|_| failed())?;
            session.last_used = Instant::now();
            *slot = Some(session);
        }
        Ok(())
    }

    pub(crate) fn expire_idle(&self) {
        if let Ok(mut slot) = self.0.try_lock()
            && slot.as_ref().is_some_and(|s| s.last_used.elapsed() >= IDLE)
        {
            *slot = None;
        }
    }

    pub(super) async fn request(
        &self,
        target: &str,
        op: &Operation,
        input: &[u8],
        mut held: Held,
    ) -> Result<std::result::Result<Response, Held>> {
        // A long-running command must not block other requests for this sandbox.
        let mut slot = self.0.try_lock().ok();
        let mut session = match slot.as_deref_mut().and_then(Option::take) {
            Some(s) => s,
            None if http::direct() => Session::start(target).await?,
            None => return Ok(Err(held)),
        };
        if !session.ready().await {
            return Ok(Err(held));
        }
        // Once delivery starts, never replay a command or return a partial channel to the cache.
        let size = session.deliver(input).await.map_err(|_| failed())?;
        held.reply(op, input.len() + size).await?;
        let mut data = vec![0; size];
        session.read(&mut data).await.map_err(|_| failed())?;
        held.resize(size).await?;
        let result = response(op, data, held)?;
        session.last_used = Instant::now();
        if let Some(mut slot) = slot {
            *slot = Some(session);
        }
        Ok(Ok(result))
    }
}

impl Session {
    async fn start(target: &str) -> Result<Self> {
        let stream = http::exec(target, &["/.sandport", "--guest-session"]).await?;
        Ok(Self {
            stream: Box::new(stream),
            remaining: 0,
            last_used: Instant::now(),
        })
    }

    // Docker adds stdout headers independently of the guest protocol's frame boundaries.
    async fn read(&mut self, mut buf: &mut [u8]) -> io::Result<()> {
        while !buf.is_empty() {
            if self.remaining == 0 {
                let stream = self.stream.read_u32().await?;
                self.remaining = self.stream.read_u32().await? as usize;
                if stream != 1 << 24 || !(1..=WIRE_LIMIT).contains(&self.remaining) {
                    return Err(io::Error::other("Invalid Docker stdout frame"));
                }
            }
            let len = self.remaining.min(buf.len());
            self.stream.read_exact(&mut buf[..len]).await?;
            self.remaining -= len;
            buf = &mut buf[len..];
        }
        Ok(())
    }

    async fn ready(&mut self) -> bool {
        // An older helper or a stale connection must be detected before sending user data.
        let nonce = uuid::Uuid::new_v4();
        let handshake = async {
            self.stream.write_all(nonce.as_bytes()).await?;
            let mut ack = [0; 17];
            self.read(&mut ack).await?;
            io::Result::Ok(ack[0] == VERSION && &ack[1..] == nonce.as_bytes())
        };
        matches!(
            timeout(Duration::from_secs(5), handshake).await,
            Ok(Ok(true))
        )
    }

    // Returns the size of the reply that follows.
    async fn deliver(&mut self, data: &[u8]) -> io::Result<usize> {
        self.stream.write_u32(data.len() as u32).await?;
        self.stream.write_all(data).await?;
        let mut length = [0; 4];
        self.read(&mut length).await?;
        let size = u32::from_be_bytes(length) as usize;
        if !(1..WIRE_LIMIT).contains(&size) {
            return Err(io::Error::other("Invalid guest reply length"));
        }
        Ok(size)
    }
}

pub(crate) fn serve_session() -> io::Result<()> {
    serve(io::stdin().lock(), io::BufWriter::new(io::stdout().lock()))
}

fn serve(mut input: impl BufRead, mut output: impl Write) -> io::Result<()> {
    while !input.fill_buf()?.is_empty() {
        let mut nonce = [0; 16];
        input.read_exact(&mut nonce)?;
        output.write_all(&[VERSION])?;
        output.write_all(&nonce)?;
        output.flush()?;
        let mut size = [0; 4];
        input.read_exact(&mut size)?;
        let len = u32::from_be_bytes(size) as usize;
        if len == 0 {
            continue;
        }
        if len > WIRE_LIMIT {
            return Err(io::Error::other("Invalid guest request length"));
        }
        let mut data = vec![0; len];
        input.read_exact(&mut data)?;
        let op = serde_json::from_slice(&data)?;
        drop(data);
        let result = serde_json::to_vec(&reply(&op)?)?;
        if result.len() >= WIRE_LIMIT {
            return Err(io::Error::other("Guest reply too large"));
        }
        output.write_all(&(result.len() as u32).to_be_bytes())?;
        output.write_all(&result)?;
        output.flush()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::{Helpers, budget};
    use super::*;
    use serde_json::Value;
    use std::io::Read;

    fn held() -> Held {
        Helpers::default().hold(&budget(64)).unwrap()
    }

    fn frame(input: &mut Vec<u8>, nonce: u128, op: Operation) {
        let body = serde_json::to_vec(&op).unwrap();
        input.extend(nonce.to_be_bytes());
        input.extend((body.len() as u32).to_be_bytes());
        input.extend(body);
    }

    fn decode(output: &mut &[u8], nonce: u128) -> Value {
        let mut header = [0; 21];
        Read::read_exact(output, &mut header).unwrap();
        assert_eq!(header[0], VERSION);
        assert_eq!(header[1..17], nonce.to_be_bytes());
        let size = u32::from_be_bytes(header[17..].try_into().unwrap()) as usize;
        serde_json::from_slice(output.split_off(..size).unwrap()).unwrap()
    }

    #[test]
    fn multiple_frames_preserve_binary_data_and_isolate_command_environments() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file").display().to_string();
        let mut input = vec![0; 20];
        for (i, name) in ["get", "atomic", "get"].into_iter().enumerate() {
            frame(
                &mut input,
                i as u128,
                Operation {
                    op: name.into(),
                    path: path.clone(),
                    data: (name == "atomic").then(|| "AAoA/w==".into()),
                    ..Default::default()
                },
            );
        }
        for (i, value) in [Some("set".into()), None].into_iter().enumerate() {
            frame(
                &mut input,
                3 + i as u128,
                Operation {
                    op: "exec_env".into(),
                    cmd: vec![
                        "/bin/sh".into(),
                        "-c".into(),
                        "echo \"$SESSION_TEST\"".into(),
                    ],
                    env_delta: [("SESSION_TEST".into(), value)].into(),
                    timeout_ms: 5000,
                    ..Default::default()
                },
            );
        }
        let mut output = vec![];
        serve(input.as_slice(), &mut output).unwrap();
        assert_eq!(output[0], VERSION);
        assert_eq!(&output[1..17], &[0; 16]);
        let mut rest = &output[17..];
        assert_eq!(decode(&mut rest, 0)["Status"], 404);
        assert_eq!(decode(&mut rest, 1)["Body"]["bytes"], 4);
        assert_eq!(decode(&mut rest, 2)["Data"], "AAoA/w==");
        assert_eq!(decode(&mut rest, 3)["Body"]["result"]["stdout"], "set\n");
        assert_eq!(decode(&mut rest, 4)["Body"]["result"]["stdout"], "\n");
        assert!(rest.is_empty());
    }

    #[test]
    fn malformed_frame_stops_session() {
        for len in [WIRE_LIMIT as u32 + 1, 42] {
            let mut input = vec![0; 16];
            input.extend(len.to_be_bytes());
            assert!(serve(input.as_slice(), io::sink()).is_err());
        }
    }

    async fn cached() -> (Sessions, tokio::io::DuplexStream) {
        let (client, guest) = tokio::io::duplex(1024);
        let sessions = Sessions::default();
        *sessions.0.lock().await = Some(Session {
            stream: Box::new(client),
            remaining: 0,
            last_used: Instant::now(),
        });
        (sessions, guest)
    }

    async fn stdout(guest: &mut tokio::io::DuplexStream, data: &[u8]) {
        guest.write_u32(1 << 24).await.unwrap();
        guest.write_u32(data.len() as u32).await.unwrap();
        guest.write_all(data).await.unwrap();
    }

    async fn accept_request(guest: &mut tokio::io::DuplexStream) {
        let mut nonce = [0; 16];
        guest.read_exact(&mut nonce).await.unwrap();
        stdout(guest, &[VERSION]).await;
        stdout(guest, &nonce).await;
        let mut request = [0; 8];
        guest.read_exact(&mut request).await.unwrap();
        assert_eq!(&request, b"\x00\x00\x00\x04test");
    }

    #[tokio::test]
    async fn successful_requests_reuse_the_same_helper_until_cancelled() {
        let (sessions, mut guest) = cached().await;
        let peer = tokio::spawn(async move {
            for _ in 0..2 {
                accept_request(&mut guest).await;
                let data = br#"{"Status":200,"Body":null,"Total":0}"#;
                let mut reply = (data.len() as u32).to_be_bytes().to_vec();
                reply.extend(data);
                for chunk in reply.chunks(3) {
                    stdout(&mut guest, chunk).await;
                }
            }
            guest
        });
        let op = Operation::default();
        for _ in 0..2 {
            let result = sessions
                .request("", &op, b"test", held())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(result.status(), 200);
        }
        let mut guest = peer.await.unwrap();
        tokio::select! {
            _ = accept_request(&mut guest) => {}
            _ = sessions.request("", &op, b"test", held()) => panic!("unexpected reply"),
        }
        assert!(sessions.0.lock().await.is_none());
        assert_eq!(guest.read(&mut [0]).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn stale_ack_never_receives_an_operation() {
        let (sessions, mut guest) = cached().await;
        let peer = tokio::spawn(async move {
            let mut ack = [VERSION; 17];
            guest.read_exact(&mut ack[1..]).await.unwrap();
            ack[1] ^= 1;
            stdout(&mut guest, &ack).await;
            assert_eq!(guest.read(&mut [0]).await.unwrap(), 0);
        });
        let result = sessions
            .request("", &Operation::default(), b"test", held())
            .await;
        assert!(result.unwrap().is_err());
        assert!(sessions.0.lock().await.is_none());
        peer.await.unwrap();
    }

    #[tokio::test]
    async fn fallback_is_allowed_only_before_delivery() {
        let op = Operation::default();
        let (old, guest) = cached().await;
        drop(guest);
        assert!(
            old.request("", &op, b"test", held())
                .await
                .unwrap()
                .is_err()
        );
        assert!(old.0.lock().await.is_none());
        for reply in [
            &b""[..],
            b"\xff\xff\xff\xff",
            b"\x00\x00\x00\x03{}",
            b"\x00\x00\x00\x02{}",
        ] {
            let (channel, mut guest) = cached().await;
            let peer = tokio::spawn(async move {
                accept_request(&mut guest).await;
                stdout(&mut guest, reply).await;
            });
            assert_eq!(
                channel
                    .request("", &op, b"test", held())
                    .await
                    .unwrap_err()
                    .status,
                502
            );
            peer.await.unwrap();
            assert!(channel.0.lock().await.is_none());
        }
    }

    #[tokio::test]
    async fn idle_expiry_only_releases_unused_channels() {
        let (sessions, mut guest) = cached().await;
        sessions.expire_idle();
        let mut slot = sessions.0.lock().await;
        slot.as_mut().unwrap().last_used -= IDLE;
        sessions.expire_idle();
        assert!(slot.is_some());
        drop(slot);
        sessions.expire_idle();
        assert!(sessions.0.lock().await.is_none());
        assert_eq!(guest.read(&mut [0]).await.unwrap(), 0);
    }
}
