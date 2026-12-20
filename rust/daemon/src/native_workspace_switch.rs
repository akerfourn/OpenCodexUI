use std::io;

use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::application_wire::invalid;
use crate::native_profile::write_connection;
use crate::native_runtime::{Connected, Context, required};
use crate::native_workspace::{self, Workspace, snapshot};
use crate::native_worktree_activity::{require_idle, source_guard};
use crate::native_worktree_permissions::WorktreePolicy;
use crate::native_worktrees::changed;
use crate::source_files::literal_directory;
use crate::source_paths::SourcePaths;

struct Switch {
    id: String,
    thread: String,
    project: String,
    source: String,
    from_id: String,
    to_id: String,
    from: String,
    to: String,
    state: String,
    expectation: Option<String>,
}

const SWITCH_COLUMNS: &str = "id,thread_id,project_id,source_id,from_workspace_id,to_workspace_id,
    from_path,to_path,state,expectation_json";

/// Coordinates workspace selection and explicit repair through the shared journals.
pub(crate) fn execute(context: &Context, request: &Value, method: &str) -> io::Result<Value> {
    let mut db = write_connection(&context.cache)?;
    match method {
        "threads.workspace.select" => {
            if let Some(switch) = begin(
                &mut db,
                required(request, "threadId")?,
                required(request, "workspaceId")?,
            )? {
                apply(context, &mut db, &switch)?;
            }
        }
        "threads.workspace.reconcile" => {
            reconcile_thread(context, &mut db, required(request, "threadId")?)?;
        }
        "projectWorkspaces.execution.reconcile" => {
            reconcile_workspace(context, &mut db, required(request, "workspaceId")?)?;
        }
        _ => return Err(invalid("Unsupported workspace recovery request.")),
    }
    Ok(Value::Null)
}

/// Freezes both same-project locations before configuring Codex.
fn begin(db: &mut Connection, thread: &str, workspace: &str) -> io::Result<Option<Switch>> {
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(io::Error::other)?;
    if read_switch(&tx, thread)?.is_some() {
        return Err(invalid(
            "Reconcile the unfinished workspace transition before selecting another worktree.",
        ));
    }
    let (project,source,from_id,from,to,kind,settings) = tx.query_row("SELECT t.project_id,t.source_id,a.id,a.path,b.path,s.kind,s.settings
        FROM threads t JOIN project_workspaces a ON a.id=t.current_workspace_id
        JOIN project_workspaces b ON b.id=?2 AND b.project_id=t.project_id AND b.source_id=t.source_id
        JOIN sources s ON s.id=t.source_id
        WHERE t.id=?1 AND a.project_id=t.project_id AND a.source_id=t.source_id AND a.path=t.cwd
        AND a.removed_at IS NULL AND b.removed_at IS NULL",
        params![thread,workspace], |row| Ok((row.get::<_,String>(0)?,row.get::<_,String>(1)?,
            row.get::<_,String>(2)?,row.get::<_,String>(3)?,row.get::<_,String>(4)?,row.get::<_,String>(5)?,row.get::<_,String>(6)?)))
        .optional().map_err(io::Error::other)?
        .ok_or_else(|| invalid("Workspace selection requires the conversation's project and source."))?;
    if from_id == workspace {
        return Ok(None);
    }
    let paths = SourcePaths::for_saved(&kind, &settings)?;
    if paths.contains(&from, &to)? || paths.contains(&to, &from)? {
        return Err(invalid(
            "Workspace selection requires separate literal directories.",
        ));
    }
    let busy: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM workspace_execution_reservations
        WHERE source_id=?1)
        OR EXISTS(SELECT 1 FROM workspace_transitions WHERE source_id=?1)
        OR EXISTS(SELECT 1 FROM workspace_moves WHERE source_id=?1)
        OR EXISTS(SELECT 1 FROM workspace_removals WHERE source_id=?1
            AND (workspace_id IN (?2,?3) OR deferred_state IS NULL OR deferred_state='processing'))",
        params![source,from_id,workspace], |row| row.get(0)).map_err(io::Error::other)?;
    if busy {
        return Err(invalid(
            "The source has an active or unresolved workspace operation.",
        ));
    }
    let id = Uuid::new_v4().to_string();
    tx.execute("INSERT INTO workspace_transitions (id,thread_id,project_id,source_id,from_workspace_id,to_workspace_id,
        from_path,to_path,state) VALUES(?,?,?,?,?,?,?,?,'preparing')",
        params![id,thread,project,source,from_id,workspace,from,to]).map_err(io::Error::other)?;
    tx.commit().map_err(io::Error::other)?;
    Ok(Some(Switch {
        id,
        thread: thread.into(),
        project,
        source,
        from_id,
        to_id: workspace.into(),
        from,
        to,
        state: "preparing".into(),
        expectation: None,
    }))
}

/// Identifies the frozen operation from either backend without using renderer paths.
fn read_switch(db: &Connection, thread: &str) -> io::Result<Option<Switch>> {
    db.query_row(
        &format!("SELECT {SWITCH_COLUMNS} FROM workspace_transitions WHERE thread_id=?"),
        [thread],
        |row| {
            Ok(Switch {
                id: row.get(0)?,
                thread: row.get(1)?,
                project: row.get(2)?,
                source: row.get(3)?,
                from_id: row.get(4)?,
                to_id: row.get(5)?,
                from: row.get(6)?,
                to: row.get(7)?,
                state: row.get(8)?,
                expectation: row.get(9)?,
            })
        },
    )
    .optional()
    .map_err(io::Error::other)
}

/// Retains ambiguous outcomes and releases only preparation that has not dispatched a resume.
fn apply(context: &Context, db: &mut Connection, switch: &Switch) -> io::Result<()> {
    let outcome = apply_checked(context, db, switch);
    if outcome.is_err() {
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(io::Error::other)?;
        tx.execute(
            "DELETE FROM workspace_transitions WHERE id=? AND state='preparing'",
            [&switch.id],
        )
        .map_err(io::Error::other)?;
        tx.execute(
            "UPDATE workspace_transitions SET state='uncertain' WHERE id=? AND state='submitting'",
            [&switch.id],
        )
        .map_err(io::Error::other)?;
        tx.commit().map_err(io::Error::other)?;
    }
    outcome
}

/// Verifies a destination resume and keeps existing approvals and sandbox scope in force.
fn apply_checked(context: &Context, db: &mut Connection, switch: &Switch) -> io::Result<()> {
    let _guard = source_guard(context, &switch.source, true)?;
    let from = native_workspace::execution(
        db,
        &switch.source,
        Some(&switch.from),
        Some(&switch.from_id),
        Some(&switch.thread),
    )?;
    let to = native_workspace::execution(
        db,
        &switch.source,
        Some(&switch.to),
        Some(&switch.to_id),
        None,
    )?;
    let client = context.connect(Some(&switch.source), false, false, false)?;
    literal_directory(&client, &switch.from)?;
    literal_directory(&client, &switch.to)?;
    let paths = [&switch.from[..], &switch.to[..]];
    require_idle(&client, &paths)?;
    let baseline = current_policy(&client, switch, &from)?;
    let policy = WorktreePolicy::for_selection(&client, &to, &from.path)?;
    let expected = policy.expectation(&baseline, &switch.to);
    if let Some(previous) = &switch.expectation {
        let previous: Value = serde_json::from_str(previous).map_err(io::Error::other)?;
        if previous != expected {
            return Err(invalid(
                "Workspace permission contract changed; the transition remains reserved.",
            ));
        }
    }
    require_idle(&client, &paths)?;
    let rows = db
        .execute(
            "UPDATE workspace_transitions SET state='submitting',expectation_json=?1
        WHERE id=?2 AND state=?3 AND expectation_json IS ?4",
            params![
                expected.to_string(),
                switch.id,
                switch.state,
                switch.expectation
            ],
        )
        .map_err(io::Error::other)?;
    if rows != 1 {
        return Err(invalid("The workspace transition reservation changed."));
    }
    let mut command = json!({"threadId":switch.thread,"workingDirectory":switch.to,"excludeTurns":true,
        "approvalPolicy":expected["approvalPolicy"],"approvalsReviewer":expected["approvalsReviewer"]});
    policy.apply(&mut command, &switch.to);
    let resumed = client.call("opencodex/thread/resume", command)?;
    policy.verify(&resumed, &switch.to, None)?;
    if resumed["thread"]["id"] != switch.thread
        || resumed["approvalPolicy"] != expected["approvalPolicy"]
        || resumed["approvalsReviewer"] != expected["approvalsReviewer"]
    {
        return Err(invalid(
            "Codex did not preserve the reviewed conversation and approval settings.",
        ));
    }
    commit(db, switch)?;
    changed(context, &switch.project, &switch.source)
}

/// Establishes the thread's current policy before creating or replacing any destination profile.
fn current_policy(client: &Connected<'_>, switch: &Switch, from: &Workspace) -> io::Result<Value> {
    let reply = client.call(
        "opencodex/thread/resume",
        json!({"threadId":switch.thread,"excludeTurns":true}),
    )?;
    let thread = &reply["thread"];
    let cwd = required(thread, "cwd")?;
    let allowed_cwd = cwd == switch.from
        || from.previous_thread_path.as_deref() == Some(cwd)
        || (switch.expectation.is_some() && cwd == switch.to);
    let profile = reply["activePermissionProfile"]["id"].as_str();
    if thread["id"] != switch.thread
        || thread["status"]["type"] != "idle"
        || thread["canAcceptDirectInput"] != true
        || !thread["source"]["subagent"].is_null()
        || !allowed_cwd
        || reply["sandbox"]["type"] != "workspaceWrite"
        || profile.is_some_and(|id| {
            id != ":workspace"
                && id != "opencodex-context"
                && !id.starts_with("opencodex-workspace-")
        })
        || reply["approvalPolicy"].is_null()
        || reply["approvalsReviewer"].is_null()
    {
        return Err(invalid(
            "Codex did not confirm an idle conversation with a supported workspace and approval policy.",
        ));
    }
    Ok(reply)
}

/// Publishes the new thread context and immutable selection history in one writer transaction.
fn commit(db: &mut Connection, switch: &Switch) -> io::Result<()> {
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(io::Error::other)?;
    let rows = tx
        .execute(
            "DELETE FROM workspace_transitions WHERE id=? AND state='submitting'",
            [&switch.id],
        )
        .map_err(io::Error::other)?;
    if rows != 1 {
        return Err(invalid("The workspace transition was already reconciled."));
    }
    let rows = tx
        .execute(
            "UPDATE threads SET current_workspace_id=?1,cwd=?2
        WHERE id=?3 AND current_workspace_id=?4 AND source_id=?5 AND project_id=?6 AND cwd=?7",
            params![
                switch.to_id,
                switch.to,
                switch.thread,
                switch.from_id,
                switch.source,
                switch.project,
                switch.from
            ],
        )
        .map_err(io::Error::other)?;
    if rows != 1 {
        return Err(invalid("The conversation's workspace association changed."));
    }
    tx.execute(
        "DELETE FROM workspace_thread_relocations WHERE thread_id=?",
        [&switch.thread],
    )
    .map_err(io::Error::other)?;
    let (turn, date) = tx
        .query_row(
            "SELECT newest_turn_id,strftime('%Y-%m-%dT%H:%M:%fZ','now') FROM threads WHERE id=?",
            [&switch.thread],
            |row| Ok((row.get::<_, Option<String>>(0)?, row.get::<_, String>(1)?)),
        )
        .map_err(io::Error::other)?;
    let event = json!({"id":switch.id,"threadId":switch.thread,"projectId":switch.project,"sourceId":switch.source,
        "afterTurnId":turn,"occurredAt":date,"from":endpoint(&tx,&switch.from_id,&switch.from)?,
        "to":endpoint(&tx,&switch.to_id,&switch.to)?});
    tx.execute(
        "INSERT INTO workspace_transition_history(id,thread_id,event_json) VALUES(?,?,?)",
        params![switch.id, switch.thread, event.to_string()],
    )
    .map_err(io::Error::other)?;
    tx.commit().map_err(io::Error::other)
}

/// Freezes the human-facing snapshot held by a selection history entry.
fn endpoint(db: &Connection, id: &str, path: &str) -> io::Result<Value> {
    let workspace = snapshot(db, id)?;
    Ok(
        json!({"workspaceId":id,"path":path,"name":workspace["name"],"isPrimary":workspace["isPrimary"]}),
    )
}

/// Reconciles a thread transition or verifies its recorded terminal turn history.
pub(crate) fn reconcile_thread(
    context: &Context,
    db: &mut Connection,
    thread: &str,
) -> io::Result<()> {
    if let Some(switch) = read_switch(db, thread)? {
        if switch.state == "preparing" {
            db.execute(
                "DELETE FROM workspace_transitions WHERE id=? AND state='preparing'",
                [&switch.id],
            )
            .map_err(io::Error::other)?;
            return changed(context, &switch.project, &switch.source);
        }
        return apply(context, db, &switch);
    }
    let reservations = collect_executions(db, "thread_id", thread)?;
    for reservation in reservations {
        recover_execution(context, db, reservation)?;
    }
    Ok(())
}

/// Reconciles all affected, independently recorded operations for a workspace.
fn reconcile_workspace(context: &Context, db: &mut Connection, workspace: &str) -> io::Result<()> {
    snapshot(db, workspace)?;
    let threads = {
        let mut statement = db.prepare("SELECT thread_id FROM workspace_transitions WHERE ? IN (from_workspace_id,to_workspace_id)")
            .map_err(io::Error::other)?;
        statement
            .query_map([workspace], |row| row.get::<_, String>(0))
            .map_err(io::Error::other)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(io::Error::other)?
    };
    for thread in threads {
        reconcile_thread(context, db, &thread)?;
    }
    for reservation in collect_executions(db, "workspace_id", workspace)? {
        recover_execution(context, db, reservation)?;
    }
    Ok(())
}

struct Execution {
    id: String,
    source: String,
    project: String,
    cwd: String,
    thread: Option<String>,
    turn: Option<String>,
    state: String,
    operation: String,
}

/// Reads only the frozen, shared execution reservations belonging to the requested identity.
fn collect_executions(db: &Connection, field: &str, key: &str) -> io::Result<Vec<Execution>> {
    let mut statement = db
        .prepare(&format!(
            "SELECT id,source_id,project_id,cwd,thread_id,turn_id,state,operation
        FROM workspace_execution_reservations WHERE {field}=?"
        ))
        .map_err(io::Error::other)?;
    statement
        .query_map([key], execution_row)
        .map_err(io::Error::other)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(io::Error::other)
}

/// Keeps unresolved optional thread and turn identities explicit.
fn execution_row(row: &Row<'_>) -> rusqlite::Result<Execution> {
    Ok(Execution {
        id: row.get(0)?,
        source: row.get(1)?,
        project: row.get(2)?,
        cwd: row.get(3)?,
        thread: row.get(4)?,
        turn: row.get(5)?,
        state: row.get(6)?,
        operation: row.get(7)?,
    })
}

/// Never repeats a possibly dispatched turn and releases it only after observing its terminal state.
fn recover_execution(
    context: &Context,
    db: &mut Connection,
    reservation: Execution,
) -> io::Result<()> {
    if reservation.thread.is_none()
        && reservation.operation == "turn"
        && crate::native_discussions::reconcile(context, db, &reservation.project, &reservation.id)?
    {
        return Ok(());
    }
    if reservation.state == "preparing" {
        db.execute(
            "DELETE FROM workspace_execution_reservations WHERE id=? AND state='preparing'",
            [&reservation.id],
        )
        .map_err(io::Error::other)?;
        return changed(context, &reservation.project, &reservation.source);
    }
    if matches!(
        reservation.operation.as_str(),
        "archive" | "unarchive" | "delete"
    ) {
        return crate::native_chat_catalog::reconcile(context, db, &reservation.id);
    }
    if reservation.operation == "rollback" {
        return crate::native_chat_edit::reconcile(context, db, &reservation.id);
    }
    let (Some(thread), Some(turn)) = (&reservation.thread, &reservation.turn) else {
        return Err(invalid(
            "Dispatched execution lacks a confirmed thread and turn identity.",
        ));
    };
    if !matches!(
        reservation.operation.as_str(),
        "turn" | "review" | "compact"
    ) {
        return Err(invalid(
            "This execution recovery requires the originating backend.",
        ));
    }
    let client = context.connect(Some(&reservation.source), false, false, false)?;
    client.paths.validate(&reservation.cwd)?;
    let reply = client.call(
        "opencodex/thread/read",
        json!({"threadId":thread,"includeTurns":false}),
    )?;
    let live = &reply["thread"];
    if live["id"] != *thread
        || live["cwd"] != reservation.cwd
        || !matches!(
            live["status"]["type"].as_str(),
            Some("idle" | "notLoaded" | "systemError")
        )
        || !crate::native_chat_history::find_turn(&client, thread, live, turn)?.is_some_and(
            |entry| {
                matches!(
                    entry["status"].as_str(),
                    Some("completed" | "interrupted" | "failed")
                )
            },
        )
    {
        return Err(invalid(
            "Codex did not confirm completion of the reserved turn.",
        ));
    }
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(io::Error::other)?;
    native_workspace::capture_context(&tx, &reservation.id).map_err(io::Error::other)?;
    tx.execute(
        "DELETE FROM workspace_execution_reservations WHERE id=? AND turn_id=?",
        params![reservation.id, turn],
    )
    .map_err(io::Error::other)?;
    tx.commit().map_err(io::Error::other)?;
    changed(context, &reservation.project, &reservation.source)
}
