use std::collections::VecDeque;
use std::io;
use std::sync::Mutex;

use rusqlite::{Connection, params};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::application_wire::invalid;
use crate::native_chat::thread_source;
use crate::native_chat_mapping as mapping;
use crate::native_profile::{self, string};
use crate::native_runtime::{Context, required};

use super::{Earlier, older_page, read_latest, turn_id};

const MAX_CURSORS: usize = 512;
const INVALID_CURSOR: &str = "The conversation history cursor is invalid. Reload the latest page.";

/// Retains recent continuations so a retry can read the same page again.
#[derive(Default)]
pub(super) struct Cursors {
    entries: Mutex<VecDeque<(String, Continuation)>>,
}

#[derive(Clone)]
struct Continuation {
    thread_id: String,
    source_id: Option<String>,
    before_turn_id: String,
    anchor_is_cached: bool,
    earlier: Earlier,
}

impl Cursors {
    /// Resolves only cursors issued by this daemon for the selected conversation and source.
    fn get(&self, token: &str, thread: &str, source: Option<&str>) -> io::Result<Continuation> {
        let entries = self
            .entries
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        entries
            .iter()
            .find(|(key, cursor)| {
                key == token && cursor.thread_id == thread && cursor.source_id.as_deref() == source
            })
            .map(|(_, cursor)| cursor.clone())
            .ok_or_else(|| invalid(INVALID_CURSOR))
    }

    /// Issues an opaque token and bounds the memory used by old or abandoned readers.
    fn insert(&self, continuation: Continuation) -> String {
        let token = Uuid::new_v4().to_string();
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if entries.len() == MAX_CURSORS {
            entries.pop_front();
        }
        entries.push_back((token.clone(), continuation));
        token
    }
}

/// Reads a page by explicit continuation, leaving the desktop history window untouched.
pub(crate) fn read_page(context: &Context, request: &Value) -> io::Result<Value> {
    let id = required(request, "threadId")?;
    let source_hint = match request.get("sourceId") {
        Some(Value::Null) => None,
        _ => Some(required(request, "sourceId")?),
    };
    let window = context.histories.window(id);
    // Order cache refreshes with desktop reads and edits of this conversation.
    let _guard = window
        .lock()
        .map_err(|_| invalid("The conversation's history is unavailable."))?;
    let mut db = native_profile::write_connection(&context.cache)?;
    let stored = native_profile::thread(&db, id)?;
    let source = thread_source(stored.as_ref(), source_hint)?;
    let (turns, next) = if request["cursor"].is_null() {
        let (thread, turns, next) =
            read_latest(context, &mut db, id, source, stored.as_ref(), false)?;
        if string(&thread["sourceId"]) != source {
            return Err(invalid(
                "The conversation's source changed while reading history.",
            ));
        }
        (turns, next)
    } else {
        let token = required(request, "cursor")?;
        let cursor = context.histories.cursors.get(token, id, source)?;
        read_previous(context, &mut db, cursor)?
    };
    let next_cursor = next
        .map(|earlier| issue_cursor(context, &db, id, source, &turns, earlier))
        .transpose()?;
    Ok(json!({"turns":mapping::turns(&db, id, &turns),"nextCursor":next_cursor}))
}

/// Resolves an older page and rejects a continuation past a removed history anchor.
fn read_previous(
    context: &Context,
    db: &mut Connection,
    cursor: Continuation,
) -> io::Result<(Vec<Value>, Option<Earlier>)> {
    let thread = &cursor.thread_id;
    let before = &cursor.before_turn_id;
    if cursor.anchor_is_cached && !has_anchor(db, thread, cursor.source_id.as_deref(), before)? {
        return Err(invalid(INVALID_CURSOR));
    }
    let (mut turns, next) = older_page(
        context,
        db,
        thread,
        cursor.source_id.as_deref(),
        cursor.earlier.clone(),
        Some(before),
    )?;
    if next.as_ref() == Some(&cursor.earlier) {
        return Err(invalid("Codex repeated a conversation history cursor."));
    }
    if let Some(overlap) = turns.iter().position(|turn| turn_id(turn) == Some(before)) {
        turns.truncate(overlap);
    }
    Ok((turns, next))
}

/// Anchors each continuation to the first turn delivered in its page.
fn issue_cursor(
    context: &Context,
    db: &Connection,
    thread: &str,
    source: Option<&str>,
    turns: &[Value],
    earlier: Earlier,
) -> io::Result<String> {
    let before = turns
        .first()
        .and_then(turn_id)
        .ok_or_else(|| invalid("The conversation cursor did not advance to any older turns."))?;
    Ok(context.histories.cursors.insert(Continuation {
        thread_id: thread.into(),
        source_id: source.map(str::to_owned),
        before_turn_id: before.into(),
        anchor_is_cached: has_anchor(db, thread, source, before)?,
        earlier,
    }))
}

/// Verifies that an anchor still belongs to the cached conversation after edits or deletion.
fn has_anchor(
    db: &Connection,
    thread: &str,
    source: Option<&str>,
    before: &str,
) -> io::Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM turns t JOIN threads h ON h.id=t.thread_id
        WHERE t.thread_id=?1 AND t.id=?2 AND h.source_id IS ?3)",
        params![thread, before, source],
        |row| row.get(0),
    )
    .map_err(io::Error::other)
}
