use std::io;

use opencodex_remote_protocol::{
    DeviceActivate, DeviceBinding, DeviceChallenge, DeviceStatus, device_label, token, valid_token,
};
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use uuid::Uuid;

use crate::store::{Result, Store, StoreError, digest};

const CODE_ALPHABET: &[u8; 32] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
const PAIRING_SECONDS: i64 = 10 * 60;
const MAX_PENDING: i64 = 128;
const MAX_INSTANCES: i64 = 32;

impl Store {
    /// Creates an expiring registration and bounds the unauthenticated pending queue.
    pub fn start_pairing(&mut self, label: &str, now: i64) -> Result<DeviceChallenge> {
        let label = device_label(label).ok_or(StoreError::Invalid("Expected a device name."))?;
        let transaction = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        transaction.execute("DELETE FROM pairings WHERE expires_at <= ?", [now])?;
        let pending: i64 = transaction.query_row(
            "SELECT COUNT(*) FROM pairings WHERE activated = 0",
            [],
            |row| row.get(0),
        )?;
        if pending >= MAX_PENDING {
            return Err(StoreError::Busy);
        }
        let user_code = user_code()?;
        let device_code = token()?;
        transaction.execute(
            "INSERT INTO pairings (id, label, code_hash, device_hash, expires_at) VALUES (?, ?, ?, ?, ?)",
            params![
                Uuid::new_v4().to_string(), label, digest(&user_code).as_slice(),
                digest(&device_code).as_slice(), now + PAIRING_SECONDS,
            ],
        )?;
        transaction.commit()?;
        Ok(DeviceChallenge {
            user_code,
            device_code,
            expires_in: PAIRING_SECONDS as u64,
        })
    }

    /// Looks up the label for explicit confirmation in the signed-in browser.
    pub fn pairing_label(&self, code: &str, now: i64) -> Result<String> {
        let code = normalized_code(code)?;
        self.0.query_row(
            "SELECT label FROM pairings WHERE code_hash = ? AND expires_at > ? AND owner IS NULL",
            params![digest(&code).as_slice(), now],
            |row| row.get(0),
        ).optional()?.ok_or(StoreError::Missing)
    }

    /// Claims the code once while allowing the same account to retry a lost response.
    pub fn approve_pairing(&self, owner: i64, code: &str, now: i64) -> Result<()> {
        let code = normalized_code(code)?;
        let approved = self.0.execute(
            "UPDATE pairings SET owner = ?1
             WHERE code_hash = ?2 AND expires_at > ?3 AND (owner IS NULL OR owner = ?1)",
            params![owner, digest(&code).as_slice(), now],
        )?;
        if approved == 0 {
            return Err(StoreError::Missing);
        }
        Ok(())
    }

    /// Reports which account approved a registration to the device that owns it.
    pub fn pairing_status(&self, device_code: &str, now: i64) -> Result<DeviceStatus> {
        let device = device_digest(device_code)?;
        let account: Option<String> = self
            .0
            .query_row(
                "SELECT a.name FROM pairings p LEFT JOIN accounts a ON a.id = p.owner
             WHERE p.device_hash = ? AND p.expires_at > ?",
                params![device.as_slice(), now],
                |row| row.get(0),
            )
            .optional()?
            .ok_or(StoreError::Missing)?;
        Ok(match account {
            None => DeviceStatus::Pending,
            Some(account) => DeviceStatus::Approved { account },
        })
    }

    /// Binds the token after local confirmation and preserves the outcome across a lost response.
    pub fn activate(&mut self, request: &DeviceActivate, now: i64) -> Result<DeviceBinding> {
        let device = device_digest(&request.device_code)?;
        if !valid_token(&request.token) {
            return Err(StoreError::Invalid("Expected a connection credential."));
        }
        let token_hash = digest(&request.token);
        let transaction = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (id, label, owner, account, activated) = transaction
            .query_row(
                "SELECT p.id, p.label, a.id, a.name, p.activated
             FROM pairings p JOIN accounts a ON a.id = p.owner
             WHERE p.device_hash = ? AND p.expires_at > ?",
                params![device.as_slice(), now],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, bool>(4)?,
                    ))
                },
            )
            .optional()?
            .ok_or(StoreError::Missing)?;
        if activated {
            let exists: bool = transaction.query_row(
                "SELECT EXISTS(SELECT 1 FROM instances WHERE id = ? AND token_hash = ? AND revoked = 0)",
                params![id, token_hash.as_slice()],
                |row| row.get(0),
            )?;
            if !exists {
                return Err(StoreError::Missing);
            }
        } else {
            let instances: i64 = transaction.query_row(
                "SELECT COUNT(*) FROM instances WHERE owner = ? AND revoked = 0",
                [owner],
                |row| row.get(0),
            )?;
            if instances >= MAX_INSTANCES {
                return Err(StoreError::Invalid(
                    "The account has reached its paired device limit.",
                ));
            }
            let inserted = transaction.execute(
                "INSERT INTO instances (id, label, owner, token_hash) VALUES (?, ?, ?, ?)
                 ON CONFLICT(token_hash) DO NOTHING",
                params![id, label, owner, token_hash.as_slice()],
            )?;
            if inserted == 0 {
                return Err(StoreError::Invalid(
                    "This connection credential was already issued.",
                ));
            }
            transaction.execute("UPDATE pairings SET activated = 1 WHERE id = ?", [&id])?;
        }
        transaction.commit()?;
        Ok(DeviceBinding { id, label, account })
    }
}

/// Samples eight symbols from a 32-character alphabet using OS randomness.
fn user_code() -> io::Result<String> {
    let mut random = [0; 8];
    getrandom::fill(&mut random).map_err(|error| io::Error::other(error.to_string()))?;
    let symbols = random.map(|byte| char::from(CODE_ALPHABET[usize::from(byte & 31)]));
    let first: String = symbols[..4].iter().collect();
    let last: String = symbols[4..].iter().collect();
    Ok(format!("{first}-{last}"))
}

/// Accepts pasted codes with or without the separator and normalizes their case.
fn normalized_code(code: &str) -> Result<String> {
    let code = code.trim().to_ascii_uppercase();
    let symbols: Vec<_> = code.bytes().filter(|byte| *byte != b'-').collect();
    if symbols.len() != 8 || symbols.iter().any(|byte| !CODE_ALPHABET.contains(byte)) {
        return Err(StoreError::Missing);
    }
    let first = std::str::from_utf8(&symbols[..4]).expect("ASCII code");
    let last = std::str::from_utf8(&symbols[4..]).expect("ASCII code");
    Ok(format!("{first}-{last}"))
}

/// Verifies that a device registration proof has the expected token format.
fn device_digest(device_code: &str) -> Result<[u8; 32]> {
    if !valid_token(device_code) {
        return Err(StoreError::Missing);
    }
    Ok(digest(device_code))
}

#[cfg(test)]
mod tests {
    use super::*;

    const CODE: &str = "ABCD-EFGH";
    const DEVICE: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
    const TOKEN: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAE";
    const OTHER_TOKEN: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAI";

    #[test]
    fn test_pairing_should_reject_expired_user_and_device_codes() {
        let store = fixture();

        assert!(matches!(
            store.pairing_label(CODE, 100),
            Err(StoreError::Missing)
        ));
        assert!(matches!(
            store.approve_pairing(1, CODE, 100),
            Err(StoreError::Missing)
        ));
        assert!(matches!(
            store.pairing_status(DEVICE, 100),
            Err(StoreError::Missing)
        ));
    }

    #[test]
    fn test_pairing_should_replay_activation_without_reissuing_a_revoked_credential() {
        let mut store = fixture();
        store.approve_pairing(1, CODE, 20).unwrap();
        assert!(matches!(
            store.approve_pairing(2, CODE, 20),
            Err(StoreError::Missing)
        ));
        let mut activation = DeviceActivate {
            device_code: DEVICE.to_owned(),
            token: TOKEN.to_owned(),
        };
        let first = store.activate(&activation, 21).unwrap();
        assert_eq!(store.activate(&activation, 22).unwrap(), first);
        assert_eq!(store.instances(1).unwrap().len(), 1);
        activation.token = OTHER_TOKEN.to_owned();
        assert!(matches!(
            store.activate(&activation, 22),
            Err(StoreError::Missing)
        ));

        store.revoke(&first.id, Some(1)).unwrap();
        store.revoke(&first.id, Some(1)).unwrap();
        activation.token = TOKEN.to_owned();
        assert!(matches!(
            store.activate(&activation, 23),
            Err(StoreError::Missing)
        ));
        assert!(matches!(
            store.instance_id(TOKEN),
            Err(StoreError::Unauthorized)
        ));
        assert!(store.instances(1).unwrap().is_empty());
    }

    /// Seeds an explicit device registration and two accounts with a fixed expiry time.
    fn fixture() -> Store {
        let store = Store::open(std::path::Path::new(":memory:")).unwrap();
        store.0.execute_batch(
            "INSERT INTO accounts (id, name, access_hash) VALUES (1, 'alice', X'01'), (2, 'bob', X'02');",
        ).unwrap();
        store.0.execute(
            "INSERT INTO pairings (id, label, code_hash, device_hash, expires_at) VALUES ('instance', 'Studio', ?, ?, 100)",
            params![digest(CODE).as_slice(), digest(DEVICE).as_slice()],
        ).unwrap();
        store
    }
}
