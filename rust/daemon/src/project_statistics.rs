use std::path::Path;

use rusqlite::{Connection, params};
use serde_json::{Value, json};

use crate::cache_queue::CacheError;
use crate::project_tasks::trim;

const COUNTERS: [&str; 5] = [
    "totalTokens",
    "inputTokens",
    "cachedInputTokens",
    "outputTokens",
    "reasoningOutputTokens",
];

/// Aggregates the latest token totals for top-level chats in the selected source's directory.
pub(crate) fn read(database: &Connection, request: &Value) -> Result<Value, CacheError> {
    let path = request["projectPath"]
        .as_str()
        .map(trim)
        .ok_or(CacheError::Invalid("Expected a project path."))?;
    let source = match request.get("sourceId") {
        Some(Value::String(source)) => Some(source.as_str()),
        Some(Value::Null) => None,
        _ => return Err(CacheError::Invalid("Expected a project source or null.")),
    };
    if path.is_empty() {
        return Ok(empty());
    }

    let mut statement = database.prepare(
        "SELECT token_usage_json FROM threads
         WHERE cwd IN (?1, ?2) AND source_id IS ?3 AND parent_thread_id IS NULL
         AND (thread_source IS NULL OR thread_source NOT LIKE 'subAgent%')",
    )?;
    let rows = statement.query_map(params![path, normalized(path), source], |row| {
        row.get::<_, Option<String>>(0)
    })?;
    let mut total = [0.0; COUNTERS.len()];
    let mut chats = 0;
    let mut covered = 0;
    for row in rows {
        chats += 1;
        if let Some(usage) = usage(row?.as_deref()) {
            covered += 1;
            for (counter, value) in total.iter_mut().zip(usage) {
                *counter += value;
            }
        }
    }
    Ok(statistics(chats, covered, total))
}

/// Matches the source's ordinary lexical spelling without inspecting its filesystem.
fn normalized(path: &str) -> Option<String> {
    if path.starts_with('/') {
        crate::source_paths::normalize_posix(path).ok()
    } else {
        crate::native_git_worktrees::lexical_absolute(Path::new(path)).ok()
    }
}

/// Ignores incomplete or malformed historic snapshots instead of counting them as observed.
fn usage(raw: Option<&str>) -> Option<[f64; COUNTERS.len()]> {
    let document = serde_json::from_str::<Value>(raw?).ok()?;
    let mut usage = [0.0; COUNTERS.len()];
    for (counter, name) in usage.iter_mut().zip(COUNTERS) {
        *counter = document["total"][name]
            .as_f64()
            .filter(|value| value.is_finite())?;
    }
    Some(usage)
}

/// Returns the usual zeroed statistics when the cache has no eligible conversations.
pub(crate) fn empty() -> Value {
    statistics(0, 0, [0.0; COUNTERS.len()])
}

/// Preserves integer wire values while retaining fractional counters recorded by older versions.
fn statistics(chats: u64, covered: u64, total: [f64; COUNTERS.len()]) -> Value {
    let token_usage: serde_json::Map<String, Value> = COUNTERS
        .into_iter()
        .zip(total)
        .map(|(key, value)| {
            let value =
                if value.fract() == 0.0 && value >= i64::MIN as f64 && value < i64::MAX as f64 {
                    json!(value as i64)
                } else {
                    json!(value)
                };
            (key.to_owned(), value)
        })
        .collect();
    json!({
        "chatCount":chats,"chatsWithTokenUsage":covered,"chatsWithoutTokenUsage":chats-covered,
        "tokenUsage":token_usage
    })
}
