mod postgres;

use crate::{Result, Sandbox};
use postgres::Postgres;
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io::{self, Error, ErrorKind},
    os::unix::fs::OpenOptionsExt,
    path::Path,
    sync::{Mutex, MutexGuard},
};

pub const DATABASE: &str = "sandport.sqlite3";

pub(crate) struct Sqlite {
    db: Mutex<Connection>,
    backend: String,
}

fn valid_id(id: &str) -> bool {
    id.strip_prefix("sbx_")
        .is_some_and(|s| s.len() == 32 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
}

fn skipped(id: &str) {
    let id = if valid_id(id) { id } else { "unknown" };
    eprintln!(
        "Sandport skipped an invalid stored sandbox record. Database row retained. Sandbox ID: {id}"
    );
}

fn check_backend(actual: &str, expected: &str) -> io::Result<()> {
    if actual != expected {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "Data belongs to another backend. Use the original --backend or a separate --data directory",
        ));
    }
    Ok(())
}

fn write(db: &Connection, b: &Sandbox) -> io::Result<()> {
    if !valid_id(&b.id) {
        return Err(Error::other("Invalid sandbox ID"));
    }
    let data = serde_json::to_string(b).map_err(Error::other)?;
    db.execute(
        "INSERT INTO sandboxes (id, data) VALUES (?1, ?2)
         ON CONFLICT(id) DO UPDATE SET data = excluded.data",
        [&b.id, &data],
    )
    .map_err(Error::other)?;
    Ok(())
}

fn legacy(path: &Path) -> io::Result<Option<Sandbox>> {
    let mut file = match File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound || e.raw_os_error() == Some(libc::ELOOP) => {
            return Ok(None);
        }
        Err(e) => return Err(e),
    };
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() > 16 << 20 {
        return Ok(None);
    }
    let mut data = Vec::new();
    io::Read::read_to_end(&mut file, &mut data)?;
    Ok(serde_json::from_slice(&data).ok())
}

fn migrate(db: &mut Connection, boxes: &Path, backend: &str) -> io::Result<()> {
    // The marker and imports commit together. Old files can never re-create deleted rows.
    let tx = db.transaction().map_err(Error::other)?;
    tx.execute_batch(
        "CREATE TABLE settings (backend TEXT NOT NULL);
         CREATE TABLE sandboxes (id TEXT PRIMARY KEY NOT NULL, data TEXT NOT NULL);
         PRAGMA user_version = 1;",
    )
    .map_err(Error::other)?;
    tx.execute("INSERT INTO settings (backend) VALUES (?1)", [backend])
        .map_err(Error::other)?;
    for entry in fs::read_dir(boxes)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(id) = name.to_str().filter(|s| valid_id(s)) else {
            eprintln!("Sandport migration skipped an invalid sandbox directory name");
            continue;
        };
        if !entry.file_type()?.is_dir() {
            eprintln!("Sandport migration skipped non-directory {id}");
            continue;
        }
        let row = legacy(&entry.path().join("rust-state.json"))?;
        let Some(b) =
            row.filter(|b| b.id == id && matches!(b.backend.as_str(), "docker" | "local"))
        else {
            eprintln!(
                "Sandport migration skipped missing or invalid metadata for {id}. Original files retained"
            );
            continue;
        };
        check_backend(&b.backend, backend)?;
        write(&tx, &b)?;
    }
    tx.commit().map_err(Error::other)
}

fn version(db: &Connection) -> io::Result<i64> {
    db.query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(Error::other)
}

impl Sqlite {
    pub fn open(dir: &Path, backend: &str) -> io::Result<Self> {
        let boxes = dir.join("boxes");
        fs::create_dir_all(&boxes)?;
        if !boxes.symlink_metadata()?.is_dir() {
            return Err(Error::other("Invalid sandbox directory"));
        }
        let mut db = Connection::open_with_flags(
            dir.join(DATABASE),
            OpenFlags::default() | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(Error::other)?;
        db.execute_batch("PRAGMA trusted_schema = OFF; PRAGMA synchronous = EXTRA;")
            .map_err(Error::other)?;
        match version(&db)? {
            0 => migrate(&mut db, &boxes, backend)?,
            1 => {
                let saved: String = db
                    .query_row("SELECT backend FROM settings", [], |row| row.get(0))
                    .map_err(Error::other)?;
                check_backend(&saved, backend)?;
            }
            _ => return Err(Error::other("Unsupported Sandport database version")),
        }
        Ok(Self {
            db: Mutex::new(db),
            backend: backend.into(),
        })
    }

    fn connection(&self) -> io::Result<MutexGuard<'_, Connection>> {
        self.db
            .lock()
            .map_err(|_| Error::other("Database lock failed"))
    }

    pub fn load(&self) -> Result<Vec<Sandbox>> {
        let db = self.connection()?;
        let mut statement = db
            .prepare("SELECT id, data FROM sandboxes")
            .map_err(Error::other)?;
        let mut rows = statement.query([]).map_err(Error::other)?;
        let mut boxes = Vec::new();
        while let Some(row) = rows.next().map_err(Error::other)? {
            // Corruption can also change the type or encoding of a value.
            let id: String = row.get(0).unwrap_or_default();
            let data: String = row.get(1).unwrap_or_default();
            let b = serde_json::from_str::<Sandbox>(&data).ok();
            let Some(b) = b.filter(|b| valid_id(&id) && b.id == id && b.backend == self.backend)
            else {
                skipped(&id);
                continue;
            };
            boxes.push(b);
        }
        Ok(boxes)
    }

    pub fn save(&self, b: &Sandbox) -> Result<()> {
        check_backend(&b.backend, &self.backend)?;
        let db = self.connection()?;
        write(&db, b)?;
        Ok(())
    }

    pub fn delete(&self, id: &str) -> Result<()> {
        self.connection()?
            .execute("DELETE FROM sandboxes WHERE id = ?1", [id])
            .map_err(Error::other)?;
        Ok(())
    }
}

const MARKER: &str = "sandport-postgres.json";

#[derive(Serialize, Deserialize)]
struct Identity {
    backend: String,
    id: String,
    ready: bool,
}

pub enum Store {
    Sqlite(Sqlite),
    Postgres(Postgres),
}

fn store_error(_: crate::ApiError) -> io::Error {
    Error::other("Could not read or write sandbox records")
}

fn selection(url: &str) -> io::Result<bool> {
    match url {
        "sqlite" => Ok(false),
        value if value.starts_with("postgres://") || value.starts_with("postgresql://") => Ok(true),
        _ => Err(Error::other(
            "SANDPORT_DATABASE_URL must be sqlite or a PostgreSQL connection URL",
        )),
    }
}

fn identity(dir: &Path) -> io::Result<Option<Identity>> {
    match fs::read(dir.join(MARKER)) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        data => {
            let m: Identity = serde_json::from_slice(&data?)
                .map_err(|_| Error::other("Invalid database marker"))?;
            if !matches!(
                m.backend.as_str(),
                "local" | "docker" | "podman" | "gvisor" | "kata" | "docker-remote"
            ) || uuid::Uuid::parse_str(&m.id).is_err()
            {
                return Err(Error::other("Invalid database marker"));
            }
            Ok(Some(m))
        }
    }
}

fn requires_pg() -> io::Error {
    Error::other("This data directory requires its original SANDPORT_DATABASE_URL for PostgreSQL")
}

impl Store {
    pub async fn connect(dir: &Path, backend: &str, url: &str) -> io::Result<Self> {
        let marker = identity(dir)?;
        if !selection(url)? {
            if marker.as_ref().is_some_and(|m| m.ready) {
                return Err(requires_pg());
            }
            let db = Sqlite::open(dir, backend)?;
            // A failed first connection never served traffic. Retire its provisional identity
            // so that a later switch cannot adopt an abandoned snapshot after new SQLite writes.
            if marker.is_some() {
                fs::remove_file(dir.join(MARKER))?;
                File::open(dir)?.sync_all()?;
            }
            return Ok(Self::Sqlite(db));
        }
        let mut m = marker.unwrap_or_else(|| Identity {
            backend: backend.into(),
            id: crate::id(),
            ready: false,
        });
        check_backend(&m.backend, backend)?;
        let rows = if !m.ready {
            let rows = if dir.join(DATABASE).try_exists()? || dir.join("boxes").try_exists()? {
                Sqlite::open(dir, backend)?.load().map_err(store_error)?
            } else {
                Vec::new()
            };
            crate::save_json(&dir.join(MARKER), &m).map_err(store_error)?;
            Some(rows)
        } else {
            None
        };
        let pg = Postgres::open(url, backend, &m.id, rows.as_deref()).await?;
        if !m.ready {
            m.ready = true;
            crate::save_json(&dir.join(MARKER), &m).map_err(store_error)?;
        }
        Ok(Self::Postgres(pg))
    }

    pub fn engine(&self) -> &'static str {
        match self {
            Self::Sqlite(_) => "sqlite",
            Self::Postgres(_) => "postgres",
        }
    }

    pub async fn disconnected(&self) {
        match self {
            Self::Sqlite(_) => std::future::pending().await,
            Self::Postgres(pg) => pg.disconnected().await,
        }
    }

    pub async fn load(&self) -> Result<Vec<Sandbox>> {
        match self {
            Self::Sqlite(db) => db.load(),
            Self::Postgres(pg) => Ok(pg.load().await?),
        }
    }

    pub async fn save(&self, b: &Sandbox) -> Result<()> {
        match self {
            Self::Sqlite(db) => db.save(b),
            Self::Postgres(pg) => Ok(pg.save(b).await?),
        }
    }

    pub async fn delete(&self, id: &str) -> Result<()> {
        match self {
            Self::Sqlite(db) => db.delete(id),
            Self::Postgres(pg) => Ok(pg.delete(id).await?),
        }
    }
}

// Offline backups always carry a portable SQLite snapshot, never a URL or PostgreSQL binding.
pub async fn snapshot(dir: &Path, url: &str) -> io::Result<Option<tempfile::TempDir>> {
    let postgres = selection(url)?;
    let Some(m) = identity(dir)? else {
        if postgres {
            return Err(Error::other(
                "No PostgreSQL binding for this data directory",
            ));
        }
        return Ok(None);
    };
    if !postgres && !m.ready {
        return Ok(None);
    }
    if !postgres || !m.ready {
        return Err(requires_pg());
    }
    let pg = Postgres::open(url, &m.backend, &m.id, None).await?;
    let temp = tempfile::tempdir()?;
    let db = Sqlite::open(temp.path(), &m.backend)?;
    for b in pg.load().await? {
        db.save(&b).map_err(store_error)?;
    }
    Ok(Some(temp))
}

pub fn verify(dir: &Path) -> io::Result<()> {
    for suffix in ["-journal", "-wal", "-shm"] {
        if dir.join(format!("{DATABASE}{suffix}")).try_exists()? {
            return Err(Error::other(
                "SQLite recovery required. Start and stop Sandport before backup",
            ));
        }
    }
    let path = dir.join(DATABASE);
    if !path.try_exists()? {
        return Ok(());
    }
    let db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(Error::other)?;
    let result: String = db
        .query_row("PRAGMA quick_check", [], |row| row.get(0))
        .map_err(Error::other)?;
    if result != "ok" || version(&db)? != 1 {
        return Err(Error::other("Invalid or unsupported Sandport database"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sandbox() -> Sandbox {
        let mut b = Sandbox::default();
        b.id = format!("sbx_{}", crate::id());
        b.backend = "local".into();
        b.state = "stopped".into();
        b
    }

    fn legacy_record(dir: &Path, b: &Sandbox) -> std::path::PathBuf {
        let path = dir.join("boxes").join(&b.id);
        fs::create_dir_all(&path).unwrap();
        let json = path.join("rust-state.json");
        fs::write(&json, serde_json::to_vec(b).unwrap()).unwrap();
        json
    }

    #[test]
    fn import_is_transactional_and_deleted_rows_stay_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let mut b = sandbox();
        let json = legacy_record(dir.path(), &b);
        assert!(Sqlite::open(dir.path(), "docker").is_err());
        let store = Sqlite::open(dir.path(), "local").unwrap();
        assert_eq!(store.load().unwrap()[0].id, b.id);
        b.state = "running".into();
        store.save(&b).unwrap();
        drop(store);
        assert!(Sqlite::open(dir.path(), "docker").is_err());
        let store = Sqlite::open(dir.path(), "local").unwrap();
        assert_eq!(store.load().unwrap()[0].state, "running");
        store.delete(&b.id).unwrap();
        drop(store);
        assert!(json.is_file());
        let store = Sqlite::open(dir.path(), "local").unwrap();
        assert!(store.load().unwrap().is_empty());
    }

    #[test]
    fn malformed_stale_and_symlink_records_cannot_replace_valid_rows() {
        let dir = tempfile::tempdir().unwrap();
        let good = sandbox();
        legacy_record(dir.path(), &good);
        let bad = legacy_record(dir.path(), &sandbox());
        fs::write(&bad, b"{").unwrap();
        let stale = legacy_record(dir.path(), &sandbox());
        fs::write(&stale, serde_json::to_vec(&good).unwrap()).unwrap();
        let linked = sandbox();
        let link = legacy_record(dir.path(), &linked);
        let target = dir.path().join("outside");
        fs::rename(&link, &target).unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let store = Sqlite::open(dir.path(), "local").unwrap();
        let rows = store.load().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, good.id);
        assert!(bad.is_file() && stale.is_file() && link.is_symlink());
    }

    #[test]
    fn a_corrupt_row_does_not_hide_the_others() {
        let dir = tempfile::tempdir().unwrap();
        let store = Sqlite::open(dir.path(), "local").unwrap();
        let good = sandbox();
        store.save(&good).unwrap();
        let mut foreign = sandbox();
        foreign.backend = "locaL".into();
        let db = store.connection().unwrap();
        let insert = "INSERT INTO sandboxes (id, data) VALUES (?1, CAST(?2 AS TEXT))";
        for data in [
            vec![0xff],
            b"{".to_vec(),
            serde_json::to_vec(&foreign).unwrap(),
        ] {
            db.execute(insert, (&foreign.id, &data)).unwrap();
            foreign.id = sandbox().id;
        }
        db.execute(insert, (vec![0xff], "{}")).unwrap();
        drop(db);
        let rows = store.load().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, good.id);
    }

    #[test]
    fn durable_records_are_bound_to_backend_and_safe_ids() {
        let dir = tempfile::tempdir().unwrap();
        let store = Sqlite::open(dir.path(), "local").unwrap();
        let mut b = sandbox();
        b.env.insert("KEY".into(), "test value".into());
        store.save(&b).unwrap();
        b.backend = "docker".into();
        assert!(store.save(&b).is_err());
        b.backend = "local".into();
        b.id = "../invalid".into();
        assert!(store.save(&b).is_err());
        drop(store);
        verify(dir.path()).unwrap();
        let store = Sqlite::open(dir.path(), "local").unwrap();
        assert_eq!(store.load().unwrap()[0].env, b.env);
    }
}
