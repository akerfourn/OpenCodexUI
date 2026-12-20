use std::fs::{self, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rusqlite::backup::{Backup, StepResult};
use rusqlite::{Connection, OpenFlags};
use uuid::Uuid;

const SCHEMA: &str = include_str!("../../../packages/opencodex-cache/schema/current.sql");
pub(crate) const BUSY_TIMEOUT: Duration = Duration::from_secs(2);
const DATABASE_FILE: &str = "opencodex-cache.sqlite";

/// Locates the cache shared with the desktop compatibility backend.
pub(crate) fn path(profile: &Path) -> PathBuf {
    profile.join("opencodex-cache").join(DATABASE_FILE)
}

/// Opens, initializes or upgrades the cache before dispatching application requests.
pub(crate) fn prepare(profile: &Path, native: bool) -> io::Result<bool> {
    let database = path(profile);
    if !database.try_exists()? {
        let legacy = profile.join("cache").join(DATABASE_FILE);
        if legacy.try_exists()? {
            if !native || !import_legacy(&legacy, &database)? {
                return Ok(false);
            }
        } else {
            initialize(&database)?;
        }
    }

    if is_current(&database)? {
        return Ok(true);
    }
    if native {
        return crate::cache_migrations::upgrade(&database);
    }
    Ok(false)
}

/// Checks schema compatibility independently of another runtime's successful open.
pub(crate) fn is_current(database: &Path) -> io::Result<bool> {
    let connection = read(database).map_err(io::Error::other)?;
    Ok(recorded_version(&connection).map_err(io::Error::other)? == Some(schema_version()))
}

/// Reads the last version only when the migration ledger has a complete sequence.
pub(crate) fn recorded_version(connection: &Connection) -> rusqlite::Result<Option<i64>> {
    let has_migrations = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'schema_migrations')",
            [],
            |row| row.get::<_, bool>(0),
        )?;
    if !has_migrations {
        return Ok(None);
    }
    connection.query_row(
        "SELECT CASE WHEN MIN(version) = 1 AND COUNT(DISTINCT version) = COUNT(*)
         AND COUNT(*) = MAX(version) THEN MAX(version) END FROM schema_migrations",
        [],
        |row| row.get(0),
    )
}

/// Returns the version stamped into the shared fresh-profile schema.
pub(crate) fn schema_version() -> i64 {
    SCHEMA
        .lines()
        .next()
        .and_then(|line| line.strip_prefix("-- Schema version: "))
        .and_then(|version| version.parse::<i64>().ok())
        .expect("generated cache schema version")
}

/// Opens an existing cache for reads without creating databases or migrating their schemas.
pub(crate) fn read(database: &Path) -> rusqlite::Result<Connection> {
    let connection = open(database, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    connection.busy_timeout(BUSY_TIMEOUT)?;
    Ok(connection)
}

/// Opens SQLite using the long-path VFS on Windows, including for WAL sidecars.
pub(crate) fn open(database: &Path, flags: OpenFlags) -> rusqlite::Result<Connection> {
    #[cfg(windows)]
    {
        // Canonical Windows paths include the namespace prefix used by Win32 for long paths.
        // If it cannot be resolved, let SQLite report the original file's open error.
        let namespaced = database
            .canonicalize()
            .unwrap_or_else(|_| database.to_path_buf());
        Connection::open_with_flags_and_vfs(namespaced, flags, "win32-longpath")
    }
    #[cfg(not(windows))]
    Connection::open_with_flags(database, flags)
}

/// Installs the current schema before exposing the file to any other process.
fn initialize(database: &Path) -> io::Result<()> {
    let temporary = StagedDatabase::new(database)?;
    let mut connection =
        open(&temporary.0, OpenFlags::SQLITE_OPEN_READ_WRITE).map_err(io::Error::other)?;
    connection
        .pragma_update(None, "foreign_keys", "ON")
        .map_err(io::Error::other)?;
    let transaction = connection.transaction().map_err(io::Error::other)?;
    let sql = SCHEMA.replace(
        "__OPENCODEX_DEFAULT_SOURCE_ID__",
        &Uuid::new_v4().to_string(),
    );
    transaction.execute_batch(&sql).map_err(io::Error::other)?;
    transaction.commit().map_err(io::Error::other)?;
    finish(connection)?;
    temporary.publish(database)
}

/// Imports a consistent legacy snapshot including committed pages still in its WAL.
fn import_legacy(legacy: &Path, database: &Path) -> io::Result<bool> {
    let source = read(legacy).map_err(io::Error::other)?;
    if crate::cache_migrations::supported_version(&source)
        .map_err(io::Error::other)?
        .is_none()
    {
        return Ok(false);
    }
    let temporary = StagedDatabase::new(database)?;
    let mut target =
        open(&temporary.0, OpenFlags::SQLITE_OPEN_READ_WRITE).map_err(io::Error::other)?;
    copy_snapshot(&source, &mut target)?;
    finish(target)?;
    drop(source);
    if !is_current(&temporary.0)? && !crate::cache_migrations::upgrade(&temporary.0)? {
        return Ok(false);
    }
    temporary.publish(database)?;
    Ok(true)
}

/// Reserves bounded time for a SQLite snapshot while another client holds its writer lock.
fn copy_snapshot(source: &Connection, target: &mut Connection) -> io::Result<()> {
    let backup = Backup::new(source, target).map_err(io::Error::other)?;
    let deadline = Instant::now() + BUSY_TIMEOUT;
    loop {
        if matches!(backup.step(-1).map_err(io::Error::other)?, StepResult::Done) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "The legacy cache is busy.",
            ));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Closes all connections before publishing the database under its shared name.
fn finish(connection: Connection) -> io::Result<()> {
    connection
        .pragma_update(None, "journal_mode", "WAL")
        .map_err(io::Error::other)?;
    connection
        .close()
        .map_err(|(_, error)| io::Error::other(error))
}

/// Refuses to pair a new main database with sidecars left behind by a different file.
fn has_orphan_sidecars(database: &Path) -> io::Result<bool> {
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut sidecar = database.as_os_str().to_os_string();
        sidecar.push(suffix);
        if Path::new(&sidecar).try_exists()? && !database.try_exists()? {
            return Ok(true);
        }
    }
    Ok(false)
}

impl StagedDatabase {
    /// Reserves a private staging name on the same filesystem as the shared cache.
    fn new(database: &Path) -> io::Result<Self> {
        if has_orphan_sidecars(database)? {
            return Err(io::Error::other(
                "The cache destination has SQLite sidecars without a database.",
            ));
        }
        let directory = database.parent().expect("cache file has a parent");
        fs::create_dir_all(directory)?;
        let temporary = directory.join(format!(".cache-{}.sqlite", Uuid::new_v4()));
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        Ok(Self(temporary))
    }

    /// Publishes an initialized cache once, preserving any concurrent creator's file.
    fn publish(&self, database: &Path) -> io::Result<()> {
        if has_orphan_sidecars(database)? {
            return Err(io::Error::other(
                "The cache destination has SQLite sidecars without a database.",
            ));
        }
        match fs::hard_link(&self.0, database) {
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
            result => result,
        }
    }
}

/// Cleans up the staging name whether a complete database was published or creation failed.
struct StagedDatabase(PathBuf);

impl Drop for StagedDatabase {
    fn drop(&mut self) {
        for suffix in ["-wal", "-shm", "-journal"] {
            let mut sidecar = self.0.as_os_str().to_os_string();
            sidecar.push(suffix);
            let _ = fs::remove_file(sidecar);
        }
        let _ = fs::remove_file(&self.0);
    }
}
