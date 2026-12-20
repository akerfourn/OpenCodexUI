use std::io;

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Serialize, Serializer};
use serde_json::{Value, json};

use super::rates;
use crate::native_profile::string;

const FIELDS: [&str; 5] = [
    "totalTokens",
    "inputTokens",
    "cachedInputTokens",
    "outputTokens",
    "reasoningOutputTokens",
];

/// Cumulative or instantaneous token counts in protocol field order.
#[derive(Clone, Copy, Default)]
pub(super) struct Breakdown(pub [i64; 5]);

impl Serialize for Breakdown {
    /// Sends the existing named token fields to the renderer and SQLite JSON column.
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut fields = serializer.serialize_map(Some(FIELDS.len()))?;
        for (field, value) in FIELDS.into_iter().zip(self.0) {
            fields.serialize_entry(field, &value)?;
        }
        fields.end()
    }
}

impl Breakdown {
    /// Reads the nonnegative integer counters returned by Codex.
    fn read(value: &Value) -> Self {
        Self(FIELDS.map(|field| value[field].as_i64().unwrap_or_default()))
    }

    /// Computes a positive increment or marks a missing or reset baseline.
    pub(super) fn delta(self, previous: Option<Self>) -> (Self, bool) {
        let Some(previous) = previous else {
            return (self, true);
        };
        let delta = std::array::from_fn(|index| self.0[index].saturating_sub(previous.0[index]));
        if delta.iter().any(|value| *value < 0) {
            (self, true)
        } else {
            (Self(delta), false)
        }
    }

    /// Accumulates a bucket or requested-period running total.
    pub(super) fn add(&mut self, other: Self) {
        for (total, delta) in self.0.iter_mut().zip(other.0) {
            *total = total.saturating_add(delta);
        }
    }
}

/// Records the source-owned token estimate and the latest per-thread counters together.
pub(super) fn observe(
    database: &mut Connection,
    source: &str,
    raw: &Value,
    requested: &Value,
    private: bool,
) -> io::Result<Value> {
    let Some((thread, turn)) = string(&raw["threadId"]).zip(string(&raw["turnId"])) else {
        return Ok(Value::Null);
    };
    let counters = &raw["tokenUsage"];
    let total = Breakdown::read(&counters["total"]);
    let last = Breakdown::read(&counters["last"]);
    let window = counters["modelContextWindow"].as_i64();
    let percent = window
        .filter(|window| *window > 0)
        .map(|window| (last.0[0] as f64 / window as f64 * 100.0).clamp(0.0, 100.0));
    let usage = json!({"threadId":thread,"turnId":turn,"total":total,"last":last,
        "contextWindowTokens":last.0[0],"modelContextWindow":window,"usedPercent":percent});
    if let Err(error) = write(
        database, source, thread, turn, total, last, window, &usage, requested,
    ) {
        eprintln!("Token usage history write failed: {error}");
    }
    if private {
        Ok(Value::Null)
    } else {
        Ok(json!({"type":"thread.tokenUsage.updated","sourceId":source,"usage":usage}))
    }
}

/// Checks existing source ownership and deduplicates counters with their execution metadata.
fn write(
    database: &mut Connection,
    source: &str,
    thread: &str,
    turn: &str,
    total: Breakdown,
    last: Breakdown,
    window: Option<i64>,
    usage: &Value,
    requested: &Value,
) -> io::Result<()> {
    let tx = database
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(io::Error::other)?;
    let owner = tx
        .query_row(
            "SELECT source_id FROM threads WHERE id=?1",
            [thread],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()
        .map_err(io::Error::other)?;
    if owner
        .as_ref()
        .is_some_and(|owner| owner.as_deref() != Some(source))
    {
        return Ok(());
    }
    if requested.is_object() {
        super::record_execution(&tx, source, thread, turn, requested, &Value::Null);
    }
    let execution = tx
        .query_row(
            "SELECT COALESCE(effective_model,requested_model),
         COALESCE(effective_reasoning_effort,requested_reasoning_effort),service_tier
         FROM turn_execution_metadata WHERE source_id=?1 AND thread_id=?2 AND turn_id=?3",
            (source, thread, turn),
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            },
        )
        .optional()
        .map_err(io::Error::other)?
        .unwrap_or_default();
    let now = rates::now(&tx)?;
    tx.execute(
        "UPDATE threads SET token_usage_json=?3 WHERE id=?1 AND source_id=?2 AND token_usage_json IS NOT ?3",
        (thread,source,usage.to_string()),
    ).map_err(io::Error::other)?;
    let [
        total_all,
        total_in,
        total_cached,
        total_out,
        total_reasoning,
    ] = total.0;
    let [last_all, last_in, last_cached, last_out, last_reasoning] = last.0;
    tx.execute(
        "INSERT INTO thread_token_usage_snapshots
         (source_id,thread_id,turn_id,observed_at,total_total_tokens,total_input_tokens,total_cached_input_tokens,
         total_output_tokens,total_reasoning_output_tokens,last_total_tokens,last_input_tokens,last_cached_input_tokens,
         last_output_tokens,last_reasoning_output_tokens,model_context_window,model,reasoning_effort,service_tier)
         SELECT ?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18
         WHERE NOT EXISTS (SELECT 1 FROM (
            SELECT * FROM thread_token_usage_snapshots WHERE source_id=?1 AND thread_id=?2 AND turn_id=?3
            ORDER BY observed_at DESC,id DESC LIMIT 1
         ) WHERE
            (total_total_tokens,total_input_tokens,total_cached_input_tokens,total_output_tokens,total_reasoning_output_tokens,
             last_total_tokens,last_input_tokens,last_cached_input_tokens,last_output_tokens,last_reasoning_output_tokens,
             model_context_window,model,reasoning_effort,service_tier)
            IS (?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18))",
        params![source,thread,turn,now,total_all,total_in,total_cached,total_out,total_reasoning,
            last_all,last_in,last_cached,last_out,last_reasoning,window,execution.0,execution.1,execution.2],
    ).map_err(io::Error::other)?;
    tx.commit().map_err(io::Error::other)
}
