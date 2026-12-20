use rusqlite::{Connection, TransactionBehavior, params};
use serde_json::{Value, json};

use crate::cache_queue::CacheError;

/// Stores rendering overrides in the shared cache without involving the engine.
pub(crate) enum Operation {
    Read,
    Set,
}

impl Operation {
    /// Resolves the presentation requests handled by the shared cache queue.
    pub fn for_request(method: &str) -> Option<Self> {
        match method {
            "messageRendering.read" => Some(Self::Read),
            "messageRendering.set" => Some(Self::Set),
            _ => None,
        }
    }

    /// Keeps the nullable rendering context in the format shared with profiles written by Node.
    pub fn execute(self, database: &mut Connection, request: &Value) -> Result<Value, CacheError> {
        let context = &request["context"];
        let thread = id(&context["threadId"])?;
        let source = match context.get("sourceId") {
            Some(Value::Null) => None,
            Some(value) => Some(id(value)?),
            None => return Err(CacheError::Invalid("Invalid message rendering identity")),
        };
        let source_key = context["sourceId"].to_string();
        match self {
            Self::Read => read(database, thread, &source_key),
            Self::Set => set(database, thread, source, &source_key, &request["entry"]),
        }
    }
}

/// Returns stable nullable Boolean values for the requested conversation and source.
fn read(database: &Connection, thread: &str, source: &str) -> Result<Value, CacheError> {
    let mut statement = database.prepare(
        "SELECT turn_id,item_id,markdown,math FROM message_rendering
        WHERE thread_id=?1 AND source_key=?2 ORDER BY turn_id,item_id",
    )?;
    let rows = statement.query_map(params![thread, source], |row| {
        Ok(
            json!({"turnId":row.get::<_,String>(0)?,"itemId":row.get::<_,String>(1)?,
            "markdown":row.get::<_,Option<bool>>(2)?,"math":row.get::<_,Option<bool>>(3)?}),
        )
    })?;
    Ok(json!(rows.collect::<rusqlite::Result<Vec<_>>>()?))
}

/// Checks current ownership and replaces or clears one item preference within the same transaction.
fn set(
    database: &mut Connection,
    thread: &str,
    source: Option<&str>,
    source_key: &str,
    entry: &Value,
) -> Result<Value, CacheError> {
    let turn = id(&entry["turnId"])?;
    let item = id(&entry["itemId"])?;
    let markdown = nullable_bool(entry.get("markdown"))?;
    let math = nullable_bool(entry.get("math"))?;
    let transaction = database.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let has_owner = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM threads WHERE id=?1 AND source_id IS ?2)",
        params![thread, source],
        |row| row.get::<_, bool>(0),
    )?;
    if !has_owner {
        return Err(CacheError::Invalid(
            "Message conversation is unavailable or its source changed",
        ));
    }
    if markdown.is_none() && math.is_none() {
        transaction.execute(
            "DELETE FROM message_rendering
            WHERE thread_id=?1 AND source_key=?2 AND turn_id=?3 AND item_id=?4",
            params![thread, source_key, turn, item],
        )?;
    } else {
        transaction.execute(
            "INSERT INTO message_rendering(thread_id,source_key,turn_id,item_id,markdown,math)
            VALUES(?1,?2,?3,?4,?5,?6) ON CONFLICT(thread_id,source_key,turn_id,item_id)
              DO UPDATE SET markdown=excluded.markdown,math=excluded.math",
            params![thread, source_key, turn, item, markdown, math],
        )?;
    }
    transaction.commit()?;
    Ok(Value::Null)
}

/// Uses the same bounded UTF-16 identity length as the renderer and legacy backend.
fn id(value: &Value) -> Result<&str, CacheError> {
    value
        .as_str()
        .filter(|value| !value.is_empty() && value.encode_utf16().take(4097).count() <= 4096)
        .ok_or(CacheError::Invalid("Invalid message rendering identity"))
}

/// Accepts only an explicit inherit, enabled or disabled value for each setting.
fn nullable_bool(value: Option<&Value>) -> Result<Option<bool>, CacheError> {
    match value {
        Some(Value::Null) => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        _ => Err(CacheError::Invalid("Invalid message rendering override")),
    }
}
