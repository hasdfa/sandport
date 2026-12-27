use super::{Sandbox, check_backend, valid_id};
use futures_util::{TryStreamExt, pin_mut};
use std::{
    io::{self, Error},
    time::Duration,
};
use tokio::{task::JoinHandle, time::timeout};
use tokio_postgres::{Client, Config, config::SslMode, types::Type};
use tokio_postgres_rustls::MakeRustlsConnect;
use tokio_util::sync::CancellationToken;

const LOCK: i64 = i64::from_be_bytes(*b"sandport");
const CONNECT: Duration = Duration::from_secs(10);

pub(crate) struct Postgres {
    client: Client,
    backend: String,
    driver: JoinHandle<()>,
    closed: CancellationToken,
}

impl Drop for Postgres {
    fn drop(&mut self) {
        self.driver.abort();
    }
}

// PostgreSQL diagnostics can contain credentials, the connection URL or a row's environment.
fn database_error(_: tokio_postgres::Error) -> Error {
    Error::other("PostgreSQL sandbox storage operation failed")
}

fn config(url: &str) -> io::Result<Config> {
    let mut cfg = url
        .parse::<Config>()
        .map_err(|_| Error::other("Invalid PostgreSQL connection URL"))?;
    if cfg.get_ssl_mode() != SslMode::Disable {
        cfg.ssl_mode(SslMode::Require);
    }
    cfg.connect_timeout(CONNECT);
    Ok(cfg)
}

fn encode(b: &Sandbox, backend: &str) -> io::Result<String> {
    check_backend(&b.backend, backend)?;
    if !valid_id(&b.id) {
        return Err(Error::other("Invalid sandbox ID"));
    }
    serde_json::to_string(b).map_err(|_| Error::other("Cannot encode sandbox metadata"))
}

impl Postgres {
    pub(super) async fn open(
        url: &str,
        backend: &str,
        identity: &str,
        init: Option<&[Sandbox]>,
    ) -> io::Result<Self> {
        let cfg = config(url)?;
        let (client, connection) =
            timeout(CONNECT, cfg.connect(MakeRustlsConnect::with_webpki_roots()))
                .await
                .map_err(|_| {
                    Error::new(io::ErrorKind::TimedOut, "PostgreSQL connection timed out")
                })?
                .map_err(|_| {
                    Error::other(
                        "Cannot connect to PostgreSQL. Check the URL, credentials and TLS settings",
                    )
                })?;
        let closed = CancellationToken::new();
        let notify = closed.clone().drop_guard();
        let driver = tokio::spawn(async move {
            let _notify = notify;
            let _ = connection.await;
        });
        let mut pg = Self {
            client,
            backend: backend.into(),
            driver,
            closed,
        };
        timeout(Duration::from_secs(60), pg.initialize(identity, init))
            .await
            .map_err(|_| {
                Error::new(
                    io::ErrorKind::TimedOut,
                    "PostgreSQL initialization timed out",
                )
            })??;
        Ok(pg)
    }

    async fn initialize(&mut self, identity: &str, init: Option<&[Sandbox]>) -> io::Result<()> {
        // After a host failure the database keeps this session, and its lock, until TCP gives up.
        // The default is two hours. Stay above the 25 seconds `disconnected` can take to notice.
        self.client
            .batch_execute(
                "SET search_path = pg_catalog;
             SET statement_timeout = '15s';
             SET lock_timeout = '3s';
             SET synchronous_commit = on;
             SET tcp_keepalives_idle = 30;
             SET tcp_keepalives_interval = 10;
             SET tcp_keepalives_count = 3;",
            )
            .await
            .map_err(database_error)?;
        let lock = self
            .client
            .query_one("SELECT pg_try_advisory_lock($1)", &[&LOCK])
            .await
            .map_err(database_error)?;
        if !lock.try_get::<_, bool>(0).map_err(database_error)? {
            return Err(Error::other(
                "PostgreSQL database is locked by another Sandport instance",
            ));
        }
        let schema = self
            .client
            .query_one(
                "SELECT to_regclass('public.sandport_settings') IS NOT NULL,
                    to_regclass('public.sandport_sandboxes') IS NOT NULL",
                &[],
            )
            .await
            .map_err(database_error)?;
        if schema.try_get::<_, bool>(0).map_err(database_error)? {
            let settings = self
                .client
                .query_one(
                    "SELECT version, backend, identity FROM public.sandport_settings",
                    &[],
                )
                .await
                .map_err(database_error)?;
            if settings.try_get::<_, i32>(0).map_err(database_error)? != 1
                || !schema.try_get::<_, bool>(1).map_err(database_error)?
            {
                return Err(Error::other(
                    "Invalid or unsupported Sandport PostgreSQL schema",
                ));
            }
            check_backend(settings.try_get(1).map_err(database_error)?, &self.backend)?;
            if settings.try_get::<_, &str>(2).map_err(database_error)? != identity {
                return Err(Error::other(
                    "PostgreSQL database belongs to another data directory",
                ));
            }
            return Ok(());
        }
        let occupied = self
            .client
            .query_opt(
                "SELECT 1 FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
             WHERE n.nspname !~ '^pg_' AND n.nspname <> 'information_schema' LIMIT 1",
                &[],
            )
            .await
            .map_err(database_error)?;
        if occupied.is_some() {
            return Err(Error::other(
                "Sandport requires a dedicated empty PostgreSQL database",
            ));
        }
        let initial = init
            .ok_or_else(|| Error::other("Expected an initialized Sandport PostgreSQL database"))?;
        let tx = self.client.transaction().await.map_err(database_error)?;
        tx.batch_execute(
            "CREATE TABLE public.sandport_settings (
                singleton boolean PRIMARY KEY DEFAULT true CHECK (singleton),
                version integer NOT NULL, backend text NOT NULL, identity text NOT NULL
             );
             CREATE TABLE public.sandport_sandboxes (id text PRIMARY KEY, data text NOT NULL);",
        )
        .await
        .map_err(database_error)?;
        tx.execute(
            "INSERT INTO public.sandport_settings (version, backend, identity) VALUES (1, $1, $2)",
            &[&self.backend, &identity],
        )
        .await
        .map_err(database_error)?;
        for batch in initial.chunks(32) {
            let mut ids = Vec::new();
            let mut data = Vec::new();
            for b in batch {
                ids.push(&b.id);
                data.push(encode(b, &self.backend)?);
            }
            tx.execute(
                "INSERT INTO public.sandport_sandboxes (id, data)
                 SELECT * FROM unnest($1::text[], $2::text[])",
                &[&ids, &data],
            )
            .await
            .map_err(database_error)?;
        }
        tx.commit().await.map_err(database_error)
    }

    // A replacement session would not own the original advisory lock. Stop serving instead.
    pub(super) async fn disconnected(&self) {
        loop {
            tokio::select! {
                _ = self.closed.cancelled() => return,
                _ = tokio::time::sleep(Duration::from_secs(5)) => {}
            }
            if !matches!(
                timeout(Duration::from_secs(20), self.client.check_connection()).await,
                Ok(Ok(()))
            ) {
                return;
            }
        }
    }

    pub(super) async fn load(&self) -> io::Result<Vec<Sandbox>> {
        timeout(Duration::from_secs(60), self.read_rows())
            .await
            .map_err(|_| Error::new(io::ErrorKind::TimedOut, "PostgreSQL load timed out"))?
    }

    async fn read_rows(&self) -> io::Result<Vec<Sandbox>> {
        let rows = self
            .client
            .query_raw(
                "SELECT id, data FROM public.sandport_sandboxes",
                std::iter::empty::<&str>(),
            )
            .await
            .map_err(database_error)?;
        pin_mut!(rows);
        let mut boxes = Vec::new();
        while let Some(row) = rows.try_next().await.map_err(database_error)? {
            let id: &str = row.try_get(0).map_err(database_error)?;
            let data: &str = row.try_get(1).map_err(database_error)?;
            let sandbox = serde_json::from_str::<Sandbox>(data).ok();
            let Some(b) =
                sandbox.filter(|b| valid_id(id) && b.id == id && b.backend == self.backend)
            else {
                eprintln!(
                    "Sandport skipped an invalid stored sandbox record. Database row retained"
                );
                continue;
            };
            boxes.push(b);
        }
        Ok(boxes)
    }

    pub(super) async fn save(&self, b: &Sandbox) -> io::Result<()> {
        let data = encode(b, &self.backend)?;
        self.client
            .execute_typed(
                "INSERT INTO public.sandport_sandboxes (id, data) VALUES ($1, $2)
             ON CONFLICT(id) DO UPDATE SET data = excluded.data",
                &[(&b.id, Type::TEXT), (&data, Type::TEXT)],
            )
            .await
            .map_err(database_error)?;
        Ok(())
    }

    pub(super) async fn delete(&self, id: &str) -> io::Result<()> {
        self.client
            .execute_typed(
                "DELETE FROM public.sandport_sandboxes WHERE id = $1",
                &[(&id, Type::TEXT)],
            )
            .await
            .map_err(database_error)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tls_is_required_unless_explicitly_disabled() {
        for suffix in ["", "?sslmode=prefer", "?sslmode=require"] {
            let cfg = config(&format!("postgresql://test@localhost/test{suffix}")).unwrap();
            assert_eq!(cfg.get_ssl_mode(), SslMode::Require);
        }
        let cfg = config("postgresql://test@localhost/test?sslmode=disable").unwrap();
        assert_eq!(cfg.get_ssl_mode(), SslMode::Disable);
        let err = config("postgresql://u:private@localhost/test?sslmode=bad").unwrap_err();
        assert!(!format!("{err:?}").contains("private"));
    }

    #[tokio::test]
    async fn tls_refusal_closes_before_login() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            assert_eq!(socket.read_u32().await.unwrap(), 8);
            assert_eq!(socket.read_u32().await.unwrap(), 80877103); // PostgreSQL SSLRequest
            socket.write_all(b"N").await.unwrap();
            assert_eq!(socket.read(&mut [0]).await.unwrap(), 0);
        });
        let url = format!("postgresql://test:private@{addr}/test");
        let err = Postgres::open(&url, "local", &crate::id(), None)
            .await
            .err()
            .expect("server refused TLS");
        assert!(!format!("{err:?}").contains("private"));
        timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn dead_sessions_release_the_lock_quickly() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let size = socket.read_u32().await.unwrap() as usize;
            socket.read_exact(&mut vec![0; size - 4]).await.unwrap();
            // AuthenticationOk, then ReadyForQuery.
            let ready = b"R\0\0\0\x08\0\0\0\0Z\0\0\0\x05I";
            socket.write_all(ready).await.unwrap();
            assert_eq!(socket.read_u8().await.unwrap(), b'Q');
            let size = socket.read_u32().await.unwrap() as usize;
            let mut sql = vec![0; size - 4];
            socket.read_exact(&mut sql).await.unwrap();
            String::from_utf8(sql).unwrap()
        });
        let url = format!("postgresql://test@{addr}/test?sslmode=disable");
        assert!(
            Postgres::open(&url, "local", &crate::id(), None)
                .await
                .is_err()
        );
        let sql = server.await.unwrap();
        for setting in ["idle = 30", "interval = 10", "count = 3"] {
            assert!(sql.contains(&format!("SET tcp_keepalives_{setting};")));
        }
    }

    #[tokio::test]
    #[ignore = "requires SANDPORT_TEST_POSTGRES_EMPTY_URL for a disposable empty database"]
    async fn exclusive_postgres_session() {
        let Ok(url) = std::env::var("SANDPORT_TEST_POSTGRES_EMPTY_URL") else {
            return;
        };
        let identity = crate::id();
        let mut b = Sandbox::default();
        b.id = format!("sbx_{}", crate::id());
        b.backend = "local".into();
        b.state = "stopped".into();
        b.env.insert("MESSAGE".into(), "quotes ' and \n".into());
        let err = Postgres::open(&url, "local", &identity, None)
            .await
            .err()
            .expect("test requires an empty database");
        assert_eq!(
            err.to_string(),
            "Expected an initialized Sandport PostgreSQL database"
        );
        // A duplicate ID must roll back both table creation and the imported records.
        let rows = vec![b.clone(), b.clone()];
        assert!(
            Postgres::open(&url, "local", &identity, Some(&rows))
                .await
                .is_err()
        );
        let pg = Postgres::open(&url, "local", &identity, Some(&rows[..1]))
            .await
            .unwrap();
        let err = Postgres::open(&url, "local", &identity, None)
            .await
            .err()
            .expect("expected an exclusive session");
        assert!(err.to_string().contains("locked by another"));
        assert_eq!(pg.load().await.unwrap()[0].env, b.env);
        let row = pg.client.query_one("SHOW tcp_keepalives_idle", &[]);
        assert_eq!(row.await.unwrap().get::<_, &str>(0), "30");
        let mut invalid = b.clone();
        invalid.backend = "docker".into();
        assert!(pg.save(&invalid).await.is_err());
        invalid.backend = "local".into();
        invalid.id = "../other".into();
        assert!(pg.save(&invalid).await.is_err());
        b.state = "running".into();
        pg.save(&b).await.unwrap();
        pg.driver.abort();
        timeout(Duration::from_secs(2), pg.disconnected())
            .await
            .unwrap();
        assert!(pg.save(&b).await.is_err());
        let err = Postgres::open(&url, "docker", &identity, None)
            .await
            .err()
            .expect("expected a backend mismatch");
        assert!(err.to_string().contains("another backend"));
        let err = Postgres::open(&url, "local", &crate::id(), Some(&[]))
            .await
            .err()
            .expect("expected a directory mismatch");
        assert!(err.to_string().contains("another data directory"));
        let pg = Postgres::open(&url, "local", &identity, Some(&rows[..1]))
            .await
            .unwrap();
        assert_eq!(pg.load().await.unwrap()[0].state, "running");
        pg.delete(&b.id).await.unwrap();
        assert!(pg.load().await.unwrap().is_empty());
        // Only this test's newly initialized, still exclusively held database can reach here.
        pg.client
            .batch_execute("DROP TABLE public.sandport_sandboxes, public.sandport_settings")
            .await
            .map_err(database_error)
            .unwrap();
    }
}
