use std::io;

use rusqlite::Connection;
use serde_json::{Value, json};

use crate::native_command_output::CommandOutputTail;
use crate::native_runtime::{Context, read_active_command, required};

const COMMAND_LIMIT: usize = 16 * 1024;
const PATH_LIMIT: usize = 4 * 1024;

/// Reads only the addressed command from an already authorized conversation.
pub(super) fn read(
    context: &Context,
    database: &Connection,
    target: &Value,
    turn_id: &str,
    item_id: &str,
) -> io::Result<Option<Value>> {
    let thread_id = required(target, "threadId")?;
    let active = read_active_command(context, target, turn_id, item_id)?;
    if active["type"] == "commandExecution" {
        return Ok(Some(project(&active, active["running"] == true)));
    }

    let turns = crate::native_profile::page_turns(database, thread_id, &[json!({"id":turn_id})])?;
    let item = turns
        .first()
        .and_then(|turn| turn["items"].as_array())
        .and_then(|items| {
            items
                .iter()
                .find(|item| item["id"] == item_id && item["type"] == "commandExecution")
        });
    Ok(item.map(|item| project(item, false)))
}

/// Exposes execution metadata and readable output from a recorded Codex command.
fn project(item: &Value, running: bool) -> Value {
    let mut output = CommandOutputTail::default();
    if let Some(text) = item["aggregatedOutput"].as_str() {
        output.push(text);
    }
    let (text, truncated) = output.view();
    let command = item["command"].as_str();
    let cwd = item["cwd"].as_str();
    let status = match item["status"].as_str() {
        status @ Some("inProgress" | "completed" | "failed" | "declined") => status,
        _ => None,
    };
    json!({
        "command": command.map(|value| bounded_label(value, COMMAND_LIMIT)),
        "cwd": cwd.map(|value| bounded_label(value, PATH_LIMIT)),
        "status": status,
        "running": running,
        "exitCode": item["exitCode"].as_i64(),
        "durationMs": item["durationMs"].as_u64(),
        "output": text,
        "outputTruncated": truncated || item["outputTruncated"] == true,
    })
}

/// Bounds command lines and directory labels without splitting a UTF-8 character.
fn bounded_label(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let end = text.floor_char_boundary(max_bytes);
    format!("{}…", &text[..end])
}
