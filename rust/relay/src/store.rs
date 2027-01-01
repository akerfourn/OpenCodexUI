use std::fmt;
use std::io;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use opencodex_remote_protocol::{DeviceBinding, token, valid_token};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use sha2::{Digest, Sha256};

pub const SESSION_SECONDS: i64 = 12 * 60 * 60;

pub type Result<T> = std::result::Result<T, StoreError>;

/// Keeps storage failures distinct from requests the relay can reject normally.
#[derive(Debug)]
pub enum StoreError {
    Invalid(&'static str),
    Unauthorized,
    Missing,
    Busy,
    Offline,
    Upgrade,
    TooLarge,
    Io(io::Error),
    Sqlite(rusqlite::Error),
}

impl fmt::Display for StoreError {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(message) => output.write_str(message),
            Self::Unauthorized => output.write_str("Authentication required."),
            Self::Missing => output.write_str("The requested resource is unavailable."),
            Self::Busy => output.write_str("Too many requests. Try again shortly."),
            Self::Offline => output.write_str("The paired device is temporarily unavailable."),
            Self::Upgrade => output.write_str("Update OpenCodexUI to read conversations on this device."),
            Self::TooLarge => output.write_str("The conversation page exceeds the relay limit."),
            Self::Io(error) => error.fmt(output),
            Self::Sqlite(error) => error.fmt(output),
        }
    }
}

impl std::error::Error for StoreError {}

impl From<io::Error> for StoreError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<rusqlite::Error> for StoreError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sqlite(error)
    }
}

/// Stores account and device credentials as verifiers, with no conversation data.
pub struct Store(pub(crate) Connection);

impl Store {
    /// Opens a relay database and applies additive migrations under a writer lock.
    pub fn open(path: &Path) -> Result<Self> {
        let mut database = Connection::open(path)?;
        database.busy_timeout(Duration::from_secs(2))?;
        database.pragma_update(None, "foreign_keys", true)?;
        let transaction = database.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let version: u32 =
            transaction.pragma_query_value(None, "user_version", |row| row.get(0))?;
        match version {
            0 => transaction.execute_batch(include_str!("schema.sql"))?,
            1 => {}
            _ => return Err(StoreError::Invalid("Unsupported relay database version.")),
        }
        transaction.commit()?;
        Ok(Self(database))
    }

    /// Provisions a local account with a new access key, displayed only by the admin command.
    pub fn create_account(&self, name: &str) -> Result<String> {
        if name.is_empty()
            || name.len() > 64
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            return Err(StoreError::Invalid(
                "Expected an account name of 1–64 letters, digits, hyphens or underscores.",
            ));
        }
        let key = token()?;
        let inserted = self.0.execute(
            "INSERT INTO accounts (name, access_hash) VALUES (?, ?) ON CONFLICT(name) DO NOTHING",
            params![name, digest(&key).as_slice()],
        )?;
        if inserted == 0 {
            return Err(StoreError::Invalid("This account already exists."));
        }
        Ok(key)
    }

    /// Exchanges the account key for a separate, expiring browser session.
    pub fn login(&mut self, name: &str, key: &str, now: i64) -> Result<String> {
        if !valid_token(key) {
            return Err(StoreError::Unauthorized);
        }
        let transaction = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let account: i64 = transaction
            .query_row(
                "SELECT id FROM accounts WHERE name = ? AND access_hash = ?",
                params![name, digest(key).as_slice()],
                |row| row.get(0),
            )
            .optional()?
            .ok_or(StoreError::Unauthorized)?;
        transaction.execute("DELETE FROM web_sessions WHERE expires_at <= ?", [now])?;
        let session = token()?;
        transaction.execute(
            "INSERT INTO web_sessions (token_hash, owner, expires_at) VALUES (?, ?, ?)",
            params![digest(&session).as_slice(), account, now + SESSION_SECONDS],
        )?;
        transaction.commit()?;
        Ok(session)
    }

    /// Resolves an unexpired browser cookie to the account that owns its requests.
    pub fn session(&self, token: &str, now: i64) -> Result<(i64, String)> {
        if !valid_token(token) {
            return Err(StoreError::Unauthorized);
        }
        self.0
            .query_row(
                "SELECT a.id, a.name FROM web_sessions s JOIN accounts a ON a.id = s.owner
             WHERE s.token_hash = ? AND s.expires_at > ?",
                params![digest(token).as_slice(), now],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?
            .ok_or(StoreError::Unauthorized)
    }

    /// Invalidates the current browser session.
    pub fn logout(&self, token: &str) -> Result<()> {
        self.0.execute(
            "DELETE FROM web_sessions WHERE token_hash = ?",
            [digest(token).as_slice()],
        )?;
        Ok(())
    }

    /// Lists only an authenticated owner's paired devices.
    pub fn instances(&self, owner: i64) -> Result<Vec<DeviceBinding>> {
        let mut statement = self.0.prepare(
            "SELECT i.id, i.label, a.name FROM instances i JOIN accounts a ON a.id = i.owner
             WHERE i.owner = ? AND i.revoked = 0 ORDER BY i.label, i.id",
        )?;
        let rows = statement.query_map([owner], |row| {
            Ok(DeviceBinding {
                id: row.get(0)?,
                label: row.get(1)?,
                account: row.get(2)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Checks ownership and revocation without disclosing whether another account owns the ID.
    pub fn require_instance(&self, owner: i64, id: &str) -> Result<()> {
        let owned: bool = self.0.query_row(
            "SELECT EXISTS(SELECT 1 FROM instances WHERE id = ?1 AND owner = ?2 AND revoked = 0)",
            params![id, owner],
            |row| row.get(0),
        )?;
        if !owned {
            return Err(StoreError::Missing);
        }
        Ok(())
    }

    /// Authenticates a daemon connection with the credential issued for that instance.
    pub fn instance_id(&self, token: &str) -> Result<String> {
        if !valid_token(token) {
            return Err(StoreError::Unauthorized);
        }
        self.0
            .query_row(
                "SELECT id FROM instances WHERE token_hash = ? AND revoked = 0",
                [digest(token).as_slice()],
                |row| row.get(0),
            )
            .optional()?
            .ok_or(StoreError::Unauthorized)
    }

    /// Revokes an instance under either its owner's session or its own credential.
    pub fn revoke(&self, id: &str, owner: Option<i64>) -> Result<()> {
        let removed = self.0.execute(
            "UPDATE instances SET revoked = 1
             WHERE id = ?1 AND (?2 IS NULL OR owner = ?2)",
            params![id, owner],
        )?;
        if removed == 0 {
            return Err(StoreError::Missing);
        }
        Ok(())
    }
}

/// Computes the verifier for a random credential before database use.
pub(crate) fn digest(value: &str) -> [u8; 32] {
    Sha256::digest(value.as_bytes()).into()
}

/// Reads wall time for expiring stored sessions and pairing challenges.
pub fn unix_time() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}
