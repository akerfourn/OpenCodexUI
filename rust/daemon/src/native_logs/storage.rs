use rusqlite::{Connection, TransactionBehavior, params};
use serde::Serialize;
use serde_json::Value;

use super::policy::{Policies, Policy};

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Log {
    pub id: String,
    #[serde(rename = "type")]
    pub severity: String,
    pub message: String,
    pub details: Value,
    pub created_at: String,
    pub storage: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
}

impl Log {
    /// Groups session storage by semantic category when present.
    pub fn group(&self) -> &str {
        self.category.as_deref().unwrap_or(&self.severity)
    }
}

/// Reads the same cursor boundaries and severity filters as the compatibility database.
pub(super) fn read(
    database: &Connection,
    before: Option<&str>,
    before_id: Option<&str>,
    types: &Value,
    limit: usize,
) -> rusqlite::Result<Vec<Log>> {
    let types = types
        .as_array()
        .map(|types| serde_json::to_string(types).expect("JSON log types"));
    let mut statement = database.prepare(
        "SELECT id,type,message,details_json,created_at,category FROM logs
         WHERE (?1 IS NULL OR created_at < ?1 OR (created_at = ?1 AND id < ?2))
           AND (?3 IS NULL OR type IN (SELECT value FROM json_each(?3)))
         ORDER BY created_at DESC,id DESC LIMIT ?4",
    )?;
    let rows = statement.query_map(params![before, before_id, types, limit as i64], |row| {
        let details: Option<String> = row.get(3)?;
        let category: Option<String> = row.get(5)?;
        Ok(Log {
            id: row.get(0)?,
            severity: row.get(1)?,
            message: row.get(2)?,
            details: details
                .map(|details| serde_json::from_str(&details).unwrap_or(Value::String(details)))
                .unwrap_or(Value::Null),
            created_at: row.get(4)?,
            storage: "persistent",
            category: category.filter(|name| name == "performanceSlowdown"),
        })
    })?;
    rows.collect()
}

/// Writes structured details and retains the original log table format.
pub(super) fn insert(database: &Connection, log: &Log) -> rusqlite::Result<()> {
    let details = (!log.details.is_null()).then(|| log.details.to_string());
    database.execute(
        "INSERT INTO logs (id,type,message,details_json,created_at,category) VALUES (?1,?2,?3,?4,?5,?6)",
        params![log.id,log.severity,log.message,details,log.created_at,log.category],
    )?;
    Ok(())
}

/// Prunes only retained categories in one transaction on the shared database.
pub(super) fn purge(database: &mut Connection, policies: Policies) -> rusqlite::Result<bool> {
    if !matches!(policies.info, Policy::Retained(_))
        && !matches!(policies.performance, Policy::Retained(_))
    {
        return Ok(false);
    }
    let transaction = database.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut removed = 0;
    if let Policy::Retained(days) = policies.info {
        removed += transaction.execute(
            "DELETE FROM logs WHERE type='info' AND (category IS NULL OR category<>'performanceSlowdown')
             AND created_at < strftime('%Y-%m-%dT%H:%M:%fZ','now',?1)",
            [format!("-{days} days")],
        )?;
    }
    if let Policy::Retained(days) = policies.performance {
        removed += transaction.execute(
            "DELETE FROM logs WHERE category='performanceSlowdown' AND created_at < strftime('%Y-%m-%dT%H:%M:%fZ','now',?1)",
            [format!("-{days} days")],
        )?;
    }
    transaction.commit()?;
    Ok(removed > 0)
}
