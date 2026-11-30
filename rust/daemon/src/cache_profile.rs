use std::fs::{self, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags};
use uuid::Uuid;

const SCHEMA: &str = include_str!("../../../packages/opencodex-cache/schema/current.sql");
pub(crate) const BUSY_TIMEOUT: Duration = Duration::from_secs(2);
const DATABASE_FILE: &str = "opencodex-cache.sqlite";

/// Locates the cache shared with the desktop compatibility backend.
pub(crate) fn path(profile: &Path) -> PathBuf {
    profile.join("opencodex-cache").join(DATABASE_FILE)
}

/// Opens current profiles and initializes new ones, leaving historical upgrades to the migrator.
pub(crate) fn prepare(profile: &Path) -> io::Result<bool> {
    let database = path(profile);
    if !database.try_exists()? {
        let legacy = profile.join("cache").join(DATABASE_FILE);
        if legacy.try_exists()? {
            return Ok(false);
        }
        publish(&database)?;
    }

    is_current(&database)
}

/// Checks schema compatibility independently of another runtime's successful open.
pub(crate) fn is_current(database: &Path) -> io::Result<bool> {
    let connection = read(database).map_err(io::Error::other)?;
    let has_migrations = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'schema_migrations')",
            [],
            |row| row.get::<_, bool>(0),
        )
        .map_err(io::Error::other)?;
    if !has_migrations {
        return Ok(false);
    }
    let version = SCHEMA
        .lines()
        .next()
        .and_then(|line| line.strip_prefix("-- Schema version: "))
        .and_then(|version| version.parse::<i64>().ok())
        .expect("generated cache schema version");
    connection
        .query_row(
            "SELECT COUNT(*) = ?1 AND MIN(version) = 1 AND MAX(version) = ?1 FROM schema_migrations",
            [version],
            |row| row.get(0),
        )
        .map_err(io::Error::other)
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

/// Publishes a complete database atomically and preserves a concurrent creator's file.
fn publish(database: &Path) -> io::Result<()> {
    let directory = database.parent().expect("cache file has a parent");
    fs::create_dir_all(directory)?;
    let temporary = directory.join(format!(".cache-{}.sqlite", Uuid::new_v4()));
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)?;
    let temporary = StagedDatabase(temporary);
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
    connection
        .pragma_update(None, "journal_mode", "WAL")
        .map_err(io::Error::other)?;
    connection
        .close()
        .map_err(|(_, error)| io::Error::other(error))?;

    match fs::hard_link(&temporary.0, database) {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        result => result,
    }
}

/// Cleans up the staging name whether a complete database was published or creation failed.
struct StagedDatabase(PathBuf);

impl Drop for StagedDatabase {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}
