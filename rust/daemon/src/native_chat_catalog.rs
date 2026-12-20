use std::collections::BTreeSet;
use std::io;

use rusqlite::{Connection, TransactionBehavior, params};
use serde_json::{Value, json};

use crate::application_wire::invalid;
use crate::native_chat::{native_status, read_thread};
use crate::native_profile::{thread, write_connection};
use crate::native_runtime::{Connected, Context, required};
use crate::native_workspace::{Operation, Reservation};

/// Reads complete source-owned catalogue pages through the same adapter used by the desktop.
pub(crate) fn list_entries(client: &Connected<'_>, mut options: Value) -> io::Result<Vec<Value>> {
    let mut entries = Vec::new();
    let mut seen = BTreeSet::new();
    options["pageSize"] = json!(100);
    options["cursor"] = Value::Null;
    loop {
        let page = client.call("opencodex/threads/list", options.clone())?;
        entries.extend(
            page["threads"]
                .as_array()
                .ok_or_else(|| invalid("Codex returned an invalid conversation catalogue."))?
                .iter()
                .cloned(),
        );
        match page.get("nextCursor") {
            Some(Value::Null) => return Ok(entries),
            Some(Value::String(cursor)) if !cursor.is_empty() && seen.insert(cursor.clone()) => {
                options["cursor"] = json!(cursor);
            }
            _ => {
                return Err(invalid(
                    "Codex returned an invalid or repeated conversation catalogue cursor.",
                ));
            }
        }
    }
}

/// Mutates only a conversation owned by the persisted local source.
pub(crate) fn execute(context: &Context, request: &Value, method: &str) -> io::Result<Value> {
    let id = required(request, "threadId")?;
    let mut db = write_connection(&context.cache)?;
    let cached = thread(&db, id)?
        .ok_or_else(|| invalid("Synchronize the conversation before changing it."))?;
    let source_id = required(&cached, "sourceId")?;
    if method == "threads.rename" {
        return rename(context, &db, id, source_id, request);
    }
    let (operation, rpc) = match method {
        "threads.archive" => (Operation::Archive, "opencodex/thread/archive"),
        "threads.unarchive" => (Operation::Unarchive, "opencodex/thread/unarchive"),
        "threads.delete" => (Operation::Delete, "opencodex/thread/delete"),
        _ => return Err(invalid("Unsupported conversation catalog operation.")),
    };
    let reservation = Reservation::acquire(&mut db, source_id, None, None, Some(id), operation)?;
    let client = context.connect(Some(source_id), false, false, false)?;
    reservation.verify_source(&client)?;
    let workspace = &reservation.workspace;
    let archived = (method == "threads.unarchive" || cached["isArchived"] == true).then_some(true);
    verify_idle(
        &client,
        id,
        &workspace.path,
        workspace.previous_thread_path.as_deref(),
        archived,
    )?;
    reservation.submitting()?;
    let response = client.call(rpc, json!({"threadId":id}))?;
    if response["thread"]["id"]
        .as_str()
        .is_some_and(|returned| returned != id)
    {
        return Err(invalid(
            "Codex returned a different conversation; reconcile before retrying.",
        ));
    }
    if method == "threads.delete" {
        reservation.confirmed_removal()?;
        reservation.finish(|tx| forget(tx, source_id, id))?;
        context.emit(json!({"type":"thread.deleted","sourceId":source_id,"threadId":id}))?;
    } else {
        let updated = reservation
            .finish(|tx| set_archived(tx, source_id, id, method == "threads.archive"))?;
        context.emit(json!({"type":"thread.metadata.updated","thread":updated}))?;
    }
    Ok(json!({"ok":true}))
}

/// Stores the user title only after its owning Codex instance acknowledges the new name.
fn rename(
    context: &Context,
    db: &Connection,
    id: &str,
    source: &str,
    request: &Value,
) -> io::Result<Value> {
    let name = request["name"]
        .as_str()
        .ok_or_else(|| invalid("Expected a conversation name."))?
        .trim();
    if name.is_empty() {
        return Ok(Value::Null);
    }
    let client = context.connect(Some(source), false, false, false)?;
    client.call(
        "opencodex/thread/name/set",
        json!({"threadId":id,"name":name}),
    )?;
    let rows = db
        .execute(
            "UPDATE threads SET custom_title=?1,title=?1,
        updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id=?2 AND source_id=?3",
            params![name, id, source],
        )
        .map_err(io::Error::other)?;
    if rows != 1 {
        return Err(invalid("The conversation's source ownership changed."));
    }
    context.emit(json!({"type":"thread.renamed","sourceId":source,"threadId":id,"name":name}))?;
    Ok(Value::Null)
}

/// Uses positive source evidence for archive recovery and a persisted acknowledgement for deletion.
pub(crate) fn reconcile(context: &Context, db: &mut Connection, id: &str) -> io::Result<()> {
    let pending = db.query_row("SELECT r.source_id,r.thread_id,r.cwd,r.operation,r.acknowledged,relocation.previous_path
        FROM workspace_execution_reservations r LEFT JOIN workspace_thread_relocations relocation
        ON relocation.thread_id=r.thread_id AND relocation.workspace_id=r.workspace_id
        WHERE r.id=? AND r.operation IN ('archive','unarchive','delete') AND r.state IN ('submitting','uncertain')",
        [id],|row|Ok(Pending { source:row.get(0)?,thread:row.get(1)?,path:row.get(2)?,operation:row.get(3)?,
            acknowledged:row.get(4)?,previous_path:row.get(5)? })).map_err(io::Error::other)?;
    if pending.operation == "delete" {
        if !pending.acknowledged {
            return Err(invalid(
                "Codex deletion was not acknowledged; the conversation remains reserved.",
            ));
        }
    } else {
        let client = context.connect(Some(&pending.source), false, false, false)?;
        verify_idle(
            &client,
            &pending.thread,
            &pending.path,
            pending.previous_path.as_deref(),
            Some(pending.operation == "archive"),
        )?;
    }
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(io::Error::other)?;
    let rows = tx.execute("DELETE FROM workspace_execution_reservations WHERE id=? AND source_id=? AND thread_id=?
        AND state IN ('submitting','uncertain') AND operation=? AND (operation!='delete' OR acknowledged=1)",
        params![id,pending.source,pending.thread,pending.operation]).map_err(io::Error::other)?;
    if rows != 1 {
        return Err(invalid(
            "The conversation operation changed while it was being reconciled.",
        ));
    }
    let event = if pending.operation == "delete" {
        forget(&tx, &pending.source, &pending.thread)?;
        json!({"type":"thread.deleted","sourceId":pending.source,"threadId":pending.thread})
    } else {
        let updated = set_archived(
            &tx,
            &pending.source,
            &pending.thread,
            pending.operation == "archive",
        )?;
        json!({"type":"thread.metadata.updated","thread":updated})
    };
    tx.commit().map_err(io::Error::other)?;
    context.emit(event)
}

struct Pending {
    source: String,
    thread: String,
    path: String,
    operation: String,
    acknowledged: bool,
    previous_path: Option<String>,
}

/// Finds positive evidence for the conversation in the expected Codex archive state.
fn archive_entry(client: &Connected<'_>, id: &str, archived: bool) -> io::Result<Value> {
    let mut cursor = Value::Null;
    let mut seen = BTreeSet::new();
    for _ in 0..100 {
        let page = client.call("opencodex/threads/list",json!({
            "archived":archived,"pageSize":100,"cursor":cursor,
            "sourceKinds":["cli","vscode","exec","appServer","subAgent","subAgentReview","subAgentCompact",
                "subAgentThreadSpawn","subAgentOther","unknown"]
        }))?;
        if let Some(entry) = page["threads"]
            .as_array()
            .and_then(|entries| entries.iter().find(|entry| entry["id"] == id))
        {
            return Ok(entry.clone());
        }
        cursor = page["nextCursor"].clone();
        if cursor.is_null() || !seen.insert(cursor.to_string()) {
            break;
        }
    }
    Err(invalid(
        "Codex did not confirm the expected archive state for this conversation.",
    ))
}

/// Rejects unrelated or busy conversations before sending a clear catalog mutation.
fn verify_idle(
    client: &Connected<'_>,
    id: &str,
    path: &str,
    previous_path: Option<&str>,
    archive_state: Option<bool>,
) -> io::Result<()> {
    let wrong_context = || {
        invalid(
            "Finish the conversation's activity and verify its workspace before changing its catalog state.",
        )
    };
    let reply = read_thread(client, id)?;
    let thread = &reply["thread"];
    if !editable_metadata(thread, id) {
        return Err(wrong_context());
    }
    if let Some(archived) = archive_state {
        let entry = archive_entry(client, id, archived)?;
        // Codex cannot resume an archived conversation. Its archive catalogue reports the
        // recorded workspace even when thread/read still returns a different cwd.
        if archived {
            if editable_metadata(&entry, id)
                && matching_path(client, &entry["projectPath"], path, previous_path)
            {
                return Ok(());
            }
            return Err(wrong_context());
        }
    }
    if matching_path(client, &thread["cwd"], path, previous_path) {
        return Ok(());
    }
    // Catalogue metadata can retain an earlier cwd after a turn. A resume with no overrides
    // exposes the effective workspace without rebinding the conversation to the expected path.
    let resumed = client.call(
        "opencodex/thread/resume",
        json!({"threadId":id,"excludeTurns":true}),
    )?;
    if editable_metadata(&resumed["thread"], id)
        && matching_path(client, &resumed["cwd"], path, previous_path)
    {
        Ok(())
    } else {
        Err(wrong_context())
    }
}

/// Keeps catalogue mutations tied to an idle instance of the expected conversation.
fn editable_metadata(thread: &Value, id: &str) -> bool {
    thread["id"] == id && matches!(native_status(thread), "idle" | "notLoaded" | "systemError")
}

/// Accepts the workspace or its explicitly recorded previous path in the source filesystem.
fn matching_path(
    client: &Connected<'_>,
    value: &Value,
    path: &str,
    previous: Option<&str>,
) -> bool {
    value.as_str().is_some_and(|cwd| {
        client.paths.same(cwd, path).unwrap_or(false)
            || previous.is_some_and(|previous| client.paths.same(cwd, previous).unwrap_or(false))
    })
}

/// Updates the shared archive marker and leaves cached turns and workspace links attached.
fn set_archived(db: &Connection, source: &str, id: &str, archived: bool) -> io::Result<Value> {
    db.execute(
        "UPDATE threads SET is_archived=?1,updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now')
        WHERE id=?2 AND source_id=?3",
        params![archived, id, source],
    )
    .map_err(io::Error::other)?;
    thread(db, id)?
        .filter(|thread| thread["sourceId"] == source)
        .ok_or_else(|| invalid("The conversation's source ownership changed."))
}

/// Removes a positively deleted conversation and lets the existing foreign keys clean up its rows.
fn forget(db: &Connection, source: &str, id: &str) -> io::Result<()> {
    db.execute(
        "DELETE FROM threads WHERE id=? AND source_id=?",
        params![id, source],
    )
    .map_err(io::Error::other)?;
    if thread(db, id)?.is_some() {
        return Err(invalid(
            "Conversation ownership changed before its deletion could be recorded.",
        ));
    }
    Ok(())
}
