use std::io;

use rusqlite::{Connection, TransactionBehavior, params};
use serde_json::{Value, json};

use crate::application_wire::invalid;
use crate::native_chat::{native_status, prepare_turn, read_thread, thread_source};
use crate::native_chat_history::{self as history, PAGE_SIZE, Page, Window, turn_id, verify_id};
use crate::native_chat_input::TurnInput;
use crate::native_profile::{self, string};
use crate::native_runtime::{Connected, Context, required};
use crate::native_workspace::{Operation, Reservation};

/// Reverts exactly the reviewed last turn. The renderer submits its replacement separately.
pub(crate) fn edit(context: &Context, request: &Value) -> io::Result<Value> {
    let id = required(request, "threadId")?;
    let window = context.histories.window(id);
    let mut window = window
        .try_lock()
        .map_err(|_| invalid("This conversation's history is already being refreshed."))?;
    let mut db = native_profile::write_connection(&context.cache)?;
    let stored = native_profile::thread(&db, id)?
        .ok_or_else(|| invalid("Synchronize the conversation before editing it."))?;
    let source = thread_source(Some(&stored), string(&request["sourceId"]))?
        .ok_or_else(|| invalid("The conversation has no execution source."))?;
    let input = TurnInput::parse(request)?;
    let client = context.connect(Some(source), false, false, false)?;
    let reservation = Reservation::acquire(
        &mut db,
        source,
        string(&request["projectPath"]),
        None,
        Some(id),
        Operation::Rollback,
    )?;
    let (metadata, _) = prepare_turn(&client, &reservation, id)?;
    let before = history::latest(&client, id, &metadata)?;
    let last = before
        .turns
        .last()
        .ok_or_else(|| invalid("There is no last turn to edit."))?;
    let target = required(last, "id")?;
    if let Some(expected) = request.get("expectedTurnId")
        && expected.as_str() != Some(target)
    {
        return Err(invalid(
            "The last turn changed. Refresh the conversation before editing it.",
        ));
    }
    if !last["items"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|item| item["type"] == "userMessage")
        || !terminal(last)
    {
        return Err(invalid("The last turn is not an editable user turn."));
    }
    let previous = previous_turn(&client, id, &before)?;
    input.prepare(&client)?;
    // Staging files can take time. Verify the tip once more before issuing a mutating RPC.
    let current = if before.paginated {
        history::live_page(&client, id, None, 1)?
    } else {
        history::latest(&client, id, &metadata)?
    };
    if current.turns.last().and_then(turn_id) != Some(target) {
        return Err(invalid(
            "The last turn changed. Refresh the conversation before editing it.",
        ));
    }
    reservation.dispatch(Some(target))?;
    let retained = rewind(
        &client,
        &reservation,
        id,
        &before,
        target,
        previous.as_deref(),
    )?;
    reservation.finish(|tx| publish(tx, id, source, target, &retained))?;
    Window::publish(context, &db, &mut window, id, source, &retained)?;
    Ok(json!({"threadId":id}))
}

/// Captures the expected retained tip, even if Codex split it into another page.
fn previous_turn(client: &Connected<'_>, id: &str, page: &Page) -> io::Result<Option<String>> {
    if let Some(turn) = page.turns.iter().rev().nth(1) {
        return Ok(turn_id(turn).map(str::to_owned));
    }
    let Some(cursor) = &page.cursor else {
        return Ok(None);
    };
    let previous = history::live_page(client, id, Some(cursor), 1)?;
    previous
        .turns
        .last()
        .and_then(turn_id)
        .map(|id| Some(id.to_owned()))
        .ok_or_else(|| invalid("Codex did not return the preceding turn."))
}

/// Uses the engine's history mode and confirms the retained prefix before altering cached turns.
fn rewind(
    client: &Connected<'_>,
    reservation: &Reservation<'_>,
    id: &str,
    before: &Page,
    target: &str,
    previous: Option<&str>,
) -> io::Result<Page> {
    let path = &reservation.workspace.path;
    if before.paginated {
        let reply = client.call(
            "opencodex/thread/revert",
            json!({"threadId":id,"beforeTurnId":target}),
        )?;
        verify_outcome(&reply["thread"], id, path)?;
        reservation.confirmed_removal()?;
        let retained = history::live_page(client, id, None, PAGE_SIZE)?;
        if retained.turns.last().and_then(turn_id) != previous
            || retained
                .turns
                .iter()
                .any(|turn| turn_id(turn) == Some(target))
        {
            return Err(invalid(
                "Codex returned an unexpected retained history. Reconcile the conversation.",
            ));
        }
        return Ok(retained);
    }
    let reply = client.call(
        "opencodex/thread/rollback",
        json!({"threadId":id,"numTurns":1}),
    )?;
    let thread = &reply["thread"];
    verify_outcome(thread, id, path)?;
    let retained = thread["turns"]
        .as_array()
        .ok_or_else(|| invalid("Codex did not confirm the retained history."))?;
    let expected = before.turns[..before.turns.len() - 1]
        .iter()
        .filter_map(turn_id);
    if retained.len() + 1 != before.turns.len() || !retained.iter().filter_map(turn_id).eq(expected)
    {
        return Err(invalid(
            "Codex did not confirm that only the approved last turn was removed.",
        ));
    }
    reservation.confirmed_removal()?;
    Ok(Page {
        turns: retained.clone(),
        cursor: None,
        paginated: false,
    })
}

/// Requires the original thread and path in a successful history mutation response.
fn verify_outcome(thread: &Value, id: &str, path: &str) -> io::Result<()> {
    verify_id(thread, id)?;
    if thread["cwd"] != path {
        return Err(invalid(
            "Codex returned a different workspace after editing the conversation.",
        ));
    }
    Ok(())
}

/// Removes only the confirmed obsolete turn and preserves all older rows and workspace contexts.
fn publish(db: &Connection, id: &str, source: &str, target: &str, page: &Page) -> io::Result<()> {
    native_profile::upsert_turns(db, id, source, &page.turns)?;
    db.execute(
        "DELETE FROM turns WHERE thread_id=? AND id=?",
        params![id, target],
    )
    .map_err(io::Error::other)?;
    db.execute(
        "DELETE FROM turn_workspace_contexts WHERE source_id=? AND thread_id=? AND turn_id=?",
        params![source, id, target],
    )
    .map_err(io::Error::other)?;
    db.execute(
        "DELETE FROM turn_execution_metadata WHERE source_id=? AND thread_id=? AND turn_id=?",
        params![source, id, target],
    )
    .map_err(io::Error::other)?;
    db.execute(
        "DELETE FROM message_rendering WHERE thread_id=? AND turn_id=?",
        params![id, target],
    )
    .map_err(io::Error::other)?;
    db.execute(
        "UPDATE threads SET token_usage_json=NULL WHERE id=? AND source_id=?
        AND json_extract(token_usage_json,'$.turnId')=?",
        params![id, source, target],
    )
    .map_err(io::Error::other)?;
    history::write_latest(db, id, source, page)
}

/// Recovers a lost reply using source evidence for the frozen target, without repeating rollback.
pub(crate) fn reconcile(context: &Context, db: &mut Connection, key: &str) -> io::Result<()> {
    let (source,id,path,target,ack,project) = db.query_row("SELECT source_id,thread_id,cwd,turn_id,acknowledged,project_id
        FROM workspace_execution_reservations WHERE id=? AND operation='rollback' AND state IN ('submitting','uncertain')",
        [key],|row|Ok((row.get::<_,String>(0)?,row.get::<_,String>(1)?,row.get::<_,String>(2)?,
            row.get::<_,Option<String>>(3)?,row.get::<_,bool>(4)?,row.get::<_,String>(5)?))).map_err(io::Error::other)?;
    let target =
        target.ok_or_else(|| invalid("The interrupted rollback lacks an identified last turn."))?;
    let client = context.connect(Some(&source), false, false, false)?;
    let reply = read_thread(&client, &id)?;
    let thread = &reply["thread"];
    verify_outcome(thread, &id, &path)?;
    if !matches!(native_status(thread), "idle" | "notLoaded" | "systemError") {
        return Err(invalid(
            "Finish the conversation's activity before recovering its history.",
        ));
    }
    let page = history::latest(&client, &id, thread)?;
    let still_exists = page.turns.iter().any(|turn| turn_id(turn) == Some(&target))
        || (!ack
            && page.cursor.is_some()
            && history::find_turn(&client, &id, thread, &target)?.is_some());
    if still_exists {
        return Err(invalid(
            "Codex still reports the approved turn. The interrupted rollback remains reserved.",
        ));
    }
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(io::Error::other)?;
    let rows = tx
        .execute(
            "DELETE FROM workspace_execution_reservations
        WHERE id=? AND thread_id=? AND source_id=? AND turn_id=? AND operation='rollback'
        AND state IN ('submitting','uncertain')",
            params![key, id, source, target],
        )
        .map_err(io::Error::other)?;
    if rows != 1 {
        return Err(invalid(
            "The rollback reservation changed while being recovered.",
        ));
    }
    publish(&tx, &id, &source, &target, &page)?;
    tx.commit().map_err(io::Error::other)?;
    crate::native_worktrees::changed(context, &project, &source)
}

/// Distinguishes completed and failed user turns from still-executing turns.
fn terminal(turn: &Value) -> bool {
    matches!(
        turn["status"].as_str(),
        Some("completed" | "interrupted" | "failed")
    )
}
