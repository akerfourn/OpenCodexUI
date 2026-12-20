mod history;
mod rates;
mod tokens;

use std::io;

use rusqlite::Connection;
use serde_json::{Value, json};

use crate::application_catalog::Source;
use crate::application_wire::invalid;
use crate::native_profile::string;
use crate::native_runtime::{Connected, Context, required};
use crate::{cache_profile, native_profile};

/// Reads source-scoped account usage and the persisted history.
pub(crate) fn execute(context: &Context, request: &Value, method: &str) -> io::Result<Value> {
    match method {
        "usage.history.read" => {
            let database = cache_profile::read(&context.cache).map_err(io::Error::other)?;
            let snapshot = database.unchecked_transaction().map_err(io::Error::other)?;
            history::read(&snapshot, request, true)
        }
        "usage.reset.consume" => consume(context, request),
        "usage.read" => read(context, string(&request["sourceId"]), "request"),
        _ => Err(invalid("Unknown usage request.")),
    }
}

/// Keeps date validation and the chart shape available if the profile cache cannot be opened.
pub(crate) fn history_without_cache(request: &Value) -> io::Result<Value> {
    let clock = Connection::open_in_memory().map_err(io::Error::other)?;
    history::read(&clock, request, false)
}

/// Refreshes usage even when an installation does not yet support the account method.
pub(crate) fn read(context: &Context, source_id: Option<&str>, reason: &str) -> io::Result<Value> {
    let Ok(source) = Source::select(&context.cache, source_id, &context.settings) else {
        return Ok(Value::Null);
    };
    let connected = context.connect(Some(&source.id), false, false, false);
    publish_read(context, &source.id, connected.as_ref().ok(), reason)
}

/// Uses the same live engine generation for a reset command and its resulting usage refresh.
fn consume(context: &Context, request: &Value) -> io::Result<Value> {
    let source = required_trimmed(
        request,
        "sourceId",
        "A source is required to consume a rate-limit reset.",
    )?;
    let credit = required_trimmed(
        request,
        "creditId",
        "A reset-credit identifier is required.",
    )?;
    let key = required_trimmed(
        request,
        "idempotencyKey",
        "An idempotency key is required to consume a reset.",
    )?;
    let connected = context.connect(Some(source), false, false, false)?;
    let result = connected.call(
        "opencodex/account/rateLimitResetCredit/consume",
        json!({"creditId":credit,"idempotencyKey":key}),
    )?;
    publish_read(context, source, Some(&connected), "resetConsume")?;
    Ok(json!({"outcome":result["outcome"]}))
}

/// Validates the identifier without rewriting the value sent to Codex.
fn required_trimmed<'a>(request: &'a Value, field: &str, message: &str) -> io::Result<&'a str> {
    request[field]
        .as_str()
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| invalid(message))
}

/// Reads once, persists the normalized result best-effort, and publishes it to the UI.
fn publish_read(
    context: &Context,
    source: &str,
    connected: Option<&Connected<'_>>,
    reason: &str,
) -> io::Result<Value> {
    let mut usage = Value::Null;
    if let Some(connected) = connected
        && let Ok(raw) = connected.call("opencodex/account/rateLimits/read", Value::Null)
    {
        let database = cache_profile::read(&context.cache).map_err(io::Error::other)?;
        if let Some(snapshot) = rates::Snapshot::from_read(&database, source, &raw)? {
            if let Err(error) = native_profile::write_connection(&context.cache)
                .and_then(|database| snapshot.save(&database, &raw, "read", reason))
            {
                eprintln!("Rate-limit history write failed: {error}");
            }
            usage = serde_json::to_value(snapshot).map_err(io::Error::other)?;
        }
    }
    context.emit(json!({"type":"usage.updated","sourceId":source,"usage":usage}))?;
    Ok(usage)
}

/// Applies a captured Codex update on the ordered cache lane before publishing its renderer DTO.
pub(crate) fn observe(database: &mut Connection, request: &Value) -> io::Result<Value> {
    let source = required(request, "sourceId")?;
    let raw = &request["payload"];
    if request["type"] == "native.usage.token" {
        return tokens::observe(
            database,
            source,
            raw,
            &request["requested"],
            request["private"] == true,
        );
    }
    let Some(snapshot) =
        rates::Snapshot::from_notification(database, source, raw, request["spark"] == true)?
    else {
        return Ok(Value::Null);
    };
    if let Err(error) = snapshot.save(database, raw, "notification", "accountRateLimitsUpdated") {
        eprintln!("Rate-limit history write failed: {error}");
    }
    Ok(json!({"type":"usage.updated","sourceId":source,"usage":snapshot}))
}

/// Keeps metadata from an acknowledged interactive turn for later token snapshots.
pub(crate) fn record_execution(
    database: &Connection,
    source: &str,
    thread: &str,
    turn: &str,
    params: &Value,
    reported: &Value,
) {
    if let Err(error) = database.execute(
        "INSERT INTO turn_execution_metadata
         (source_id,thread_id,turn_id,requested_model,effective_model,requested_reasoning_effort,
          effective_reasoning_effort,service_tier,first_observed_at,updated_at)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,strftime('%Y-%m-%dT%H:%M:%fZ','now'),strftime('%Y-%m-%dT%H:%M:%fZ','now'))
         ON CONFLICT(source_id,thread_id,turn_id) DO UPDATE SET
          requested_model=COALESCE(excluded.requested_model,turn_execution_metadata.requested_model),
          effective_model=COALESCE(excluded.effective_model,turn_execution_metadata.effective_model),
          requested_reasoning_effort=COALESCE(excluded.requested_reasoning_effort,turn_execution_metadata.requested_reasoning_effort),
          effective_reasoning_effort=COALESCE(excluded.effective_reasoning_effort,turn_execution_metadata.effective_reasoning_effort),
          service_tier=COALESCE(excluded.service_tier,turn_execution_metadata.service_tier),
          updated_at=excluded.updated_at",
        rusqlite::params![source,thread,turn,string(&params["model"]),string(&reported["model"]),
            string(&params["effort"]), string(&reported["reasoningEffort"]).or_else(|| string(&reported["effort"])),
            string(&reported["serviceTier"]).or_else(|| string(&params["serviceTier"]))],
    ) {
        eprintln!("Turn execution metadata write failed: {error}");
    }
}
