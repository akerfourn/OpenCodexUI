use std::collections::BTreeSet;
use std::io;

use serde_json::{Value, json};

use crate::application_wire::invalid;
use crate::native_profile::string;
use crate::native_runtime::{Connected, required};

use super::{PAGE_SIZE, Page};

/// Reads the real turn page for modern history and the complete snapshot for older engines.
pub(crate) fn latest(client: &Connected<'_>, id: &str, thread: &Value) -> io::Result<Page> {
    if thread["historyMode"] == "paginated" {
        return live_page(client, id, None, PAGE_SIZE);
    }
    let turns = legacy_turns(client, id)?;
    Ok(Page {
        turns,
        cursor: None,
        paginated: false,
    })
}

/// Loads a full source page and verifies that any item continuation belongs to its turn.
pub(crate) fn live_page(
    client: &Connected<'_>,
    id: &str,
    cursor: Option<&str>,
    limit: usize,
) -> io::Result<Page> {
    let reply = client.call(
        "opencodex/thread/turns/list",
        json!({
            "threadId":id,"cursor":cursor,"limit":limit,"sortDirection":"desc","itemsView":"full"
        }),
    )?;
    let mut turns = reply["data"]
        .as_array()
        .cloned()
        .ok_or_else(|| invalid("Codex returned an invalid turn page."))?;
    if turns.len() > limit {
        return Err(invalid("Codex returned more turns than requested."));
    }
    verify_turns(&turns)?;
    for turn in &mut turns {
        if !turn["items"].is_array()
            || turn["itemsView"]
                .as_str()
                .is_some_and(|view| view != "full")
        {
            turn["items"] = json!(read_items(client, id, required(turn, "id")?)?);
            turn["itemsView"] = json!("full");
        }
    }
    turns.reverse();
    Ok(Page {
        turns,
        cursor: next_cursor(&reply)?,
        paginated: true,
    })
}

/// Searches a bounded source history for positive turn evidence during recovery.
pub(crate) fn find_turn(
    client: &Connected<'_>,
    thread: &str,
    metadata: &Value,
    id: &str,
) -> io::Result<Option<Value>> {
    if metadata["historyMode"] != "paginated" {
        return Ok(legacy_turns(client, thread)?
            .into_iter()
            .find(|turn| turn_id(turn) == Some(id)));
    }
    let mut cursor = None;
    let mut seen = BTreeSet::new();
    for _ in 0..100 {
        let reply = client.call("opencodex/thread/turns/list",json!({
            "threadId":thread,"cursor":cursor,"limit":100,"sortDirection":"desc","itemsView":"summary"
        }))?;
        let turns = reply["data"]
            .as_array()
            .ok_or_else(|| invalid("Codex returned an invalid turn page."))?;
        verify_turns(turns)?;
        if let Some(turn) = turns.iter().find(|turn| turn_id(turn) == Some(id)) {
            return Ok(Some(turn.clone()));
        }
        cursor = next_cursor(&reply)?;
        let Some(next) = &cursor else {
            return Ok(None);
        };
        if !seen.insert(next.clone()) {
            break;
        }
    }
    Err(invalid(
        "Codex did not return a complete history to reconcile the conversation.",
    ))
}

/// Loads a complete legacy history without interpreting a missing array as an empty thread.
pub(super) fn legacy_turns(client: &Connected<'_>, id: &str) -> io::Result<Vec<Value>> {
    let result = client.call(
        "opencodex/thread/read",
        json!({"threadId":id,"includeTurns":true}),
    )?;
    let thread = &result["thread"];
    verify_id(thread, id)?;
    let turns = thread["turns"]
        .as_array()
        .ok_or_else(|| invalid("Codex did not return the conversation history."))?;
    verify_turns(turns)?;
    Ok(turns.clone())
}

/// Hydrates truncated item views from the actual source and bounds repeated cursors.
fn read_items(client: &Connected<'_>, thread: &str, turn: &str) -> io::Result<Vec<Value>> {
    let mut items = Vec::new();
    let mut cursor = None;
    let mut seen = BTreeSet::new();
    for _ in 0..100 {
        let reply = client.call(
            "opencodex/thread/items/list",
            json!({
                "threadId":thread,"turnId":turn,"cursor":cursor,"limit":200,"sortDirection":"asc"
            }),
        )?;
        for row in reply["data"]
            .as_array()
            .ok_or_else(|| invalid("Codex returned an invalid item page."))?
        {
            if row["turnId"] != turn || !row["item"].is_object() {
                return Err(invalid("Codex returned a history item from another turn."));
            }
            items.push(row["item"].clone());
        }
        cursor = next_cursor(&reply)?;
        let Some(next) = &cursor else {
            return Ok(items);
        };
        if !seen.insert(next.clone()) {
            break;
        }
    }
    Err(invalid(
        "Codex did not return a complete turn item history.",
    ))
}

/// Accepts only identified, distinct source turns.
fn verify_turns(turns: &[Value]) -> io::Result<()> {
    let mut ids = BTreeSet::new();
    if turns
        .iter()
        .any(|turn| !turn_id(turn).is_some_and(|id| ids.insert(id)))
    {
        return Err(invalid(
            "Codex returned invalid or duplicate history turn identities.",
        ));
    }
    Ok(())
}

/// Reads a nonempty durable turn identity.
pub(crate) fn turn_id(turn: &Value) -> Option<&str> {
    string(&turn["id"])
}

/// Checks the source response against the conversation under synchronization.
pub(crate) fn verify_id(thread: &Value, id: &str) -> io::Result<()> {
    if thread["id"] != id {
        return Err(invalid("Codex returned a different conversation."));
    }
    Ok(())
}

/// Requires an explicit continuation or a positively terminal page.
fn next_cursor(reply: &Value) -> io::Result<Option<String>> {
    match reply.get("nextCursor") {
        Some(Value::Null) => Ok(None),
        Some(Value::String(cursor)) if !cursor.is_empty() => Ok(Some(cursor.clone())),
        _ => Err(invalid("Codex did not return a valid history cursor.")),
    }
}
