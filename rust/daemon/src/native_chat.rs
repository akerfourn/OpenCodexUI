use std::collections::{BTreeMap, BTreeSet};
use std::io;

use rusqlite::TransactionBehavior;
use serde_json::{Value, json};

use crate::application_wire::invalid;
use crate::native_chat_input::TurnInput;
use crate::native_chat_send::{Retry, TurnSend};
use crate::native_profile::string;
use crate::native_runtime::{Connected, Context, required};
use crate::native_sessions::definitive_rejection;
use crate::native_workspace::{Operation, Reservation};
use crate::native_worktree_permissions::{WorktreePolicy, matches_thread_location};
use crate::source_files::require_directory;
use crate::{cache_profile, native_chat_mapping as mapping, native_profile, native_workspace};

/// Owns the project chat operations behind the existing application request DTOs.
pub(crate) fn execute(context: &Context, request: &Value) -> io::Result<Value> {
    let method = request["type"].as_str().unwrap_or_default();
    match method {
        "threads.list" => list(context, request),
        "threads.subAgents.list" => crate::native_thread_hierarchy::list(context, request),
        "threads.create" => create(context, request, None),
        "threads.open" | "threads.readReadonly" | "threads.recover" => {
            crate::native_chat_history::open(context, request, method == "threads.recover")
        }
        "threads.readPage" => crate::native_chat_history::read_page(context, request),
        "threads.loadOlder" => crate::native_chat_history::load_older(context, request),
        "threads.rename" | "threads.archive" | "threads.unarchive" | "threads.delete" => {
            crate::native_chat_catalog::execute(context, request, method)
        }
        "threads.updateComposerSettings" => {
            let database = native_profile::write_connection(&context.cache)?;
            native_profile::composer(&database, required(request, "threadId")?, request)
        }
        "turn.start" | "turn.steer" => send(context, request, method),
        "turn.editLast" => crate::native_chat_edit::edit(context, request),
        "thread.review" => maintain(context, request, Operation::Review),
        "thread.compact" => maintain(context, request, Operation::Compact),
        "turn.interrupt"
        | "threads.runtimeStatus.read"
        | "threads.goal.read"
        | "threads.goal.set"
        | "threads.goal.clear" => control(context, request, method, None),
        _ => Err(invalid("Unknown native chat request.")),
    }
}

/// Resolves a repeated composer send before allowing any mutation on the source.
fn send(context: &Context, request: &Value, method: &str) -> io::Result<Value> {
    let send = TurnSend::parse(request)?;
    let mut created_thread = None;
    if let Some(send) = &send {
        match send.resolve(context, true)? {
            Retry::Return(response) => return Ok(response),
            Retry::Send { thread_id } => created_thread = thread_id,
        }
    }
    let result = if method == "turn.start" {
        start(context, request, send.as_ref(), created_thread.as_deref())
    } else {
        control(context, request, method, send.as_ref())
    };
    match (result, send) {
        (Err(error), Some(send)) if !definitive_rejection(&error) => {
            match send.resolve(context, false)? {
                Retry::Return(response) => Ok(response),
                Retry::Send { .. } => Err(error),
            }
        }
        (result, _) => result,
    }
}

/// Lists current and archived conversations without contacting unrelated sources.
fn list(context: &Context, request: &Value) -> io::Result<Value> {
    let scope = request["scope"]
        .as_str()
        .ok_or_else(|| invalid("Expected a conversation list scope."))?;
    let path = match scope {
        "currentProject" => Some(required(request, "projectPath")?),
        "all" => None,
        _ => return Err(invalid("Unknown conversation list scope.")),
    };
    let source_id = string(&request["sourceId"]);
    let search = request["searchTerm"]
        .as_str()
        .filter(|search| !search.is_empty());
    let archived = request["archived"] == true;
    let database = cache_profile::read(&context.cache).map_err(io::Error::other)?;
    let cached = native_profile::threads(&database, path, source_id, archived, search)?;
    let mut previous: BTreeMap<_, _> = cached
        .into_iter()
        .map(|thread| (thread["id"].as_str().unwrap_or_default().to_owned(), thread))
        .collect();
    let mut threads = Vec::new();
    if let Some(source_id) = source_id {
        match context.connect(Some(source_id), false, false, false) {
            Ok(source) => {
                let mut writer = native_profile::write_connection(&context.cache).ok();
                let cwd = path
                    .map(|path| native_profile::project_paths(&database, path, source_id))
                    .transpose()?;
                let rows = crate::native_chat_catalog::list_entries(
                    &source,
                    json!({"archived":archived,
                    "searchTerm":search,"workingDirectories":cwd,"sortBy":"updatedAt"}),
                )?;
                let tx = writer
                    .as_mut()
                    .map(|db| db.transaction_with_behavior(TransactionBehavior::Immediate))
                    .transpose()
                    .map_err(io::Error::other)?;
                let db = tx.as_deref().unwrap_or(&database);
                source.verify_current(db)?;
                for row in &rows {
                    let Some(id) = string(&row["id"]) else {
                        continue;
                    };
                    if row["parentThreadId"].is_string() || !row["subAgentSource"].is_null() {
                        continue;
                    }
                    let mut thread = mapping::thread(
                        db,
                        row,
                        source_id,
                        &Value::Null,
                        &Value::Null,
                        archived,
                        true,
                    );
                    let previously_known = previous.remove(id).is_some();
                    let stored = native_profile::thread(db, id)?;
                    if previously_known && stored.is_none() {
                        continue;
                    }
                    if let Some(stored) = stored {
                        if stored["sourceId"] != source_id {
                            continue;
                        }
                        merge_display(&mut thread, &stored);
                    } else if let Some(path) = string(&thread["projectPath"]) {
                        if crate::native_discussions::owns_path(db, source_id, path)? {
                            continue;
                        }
                        if tx.is_some()
                            && let Ok(workspace) =
                                native_workspace::index_workspace(db, source_id, path, None)
                        {
                            native_profile::write_thread(db, &workspace, &thread)?;
                        }
                    }
                    threads.push(thread);
                }
                if let Some(tx) = tx {
                    tx.commit().map_err(io::Error::other)?;
                }
            }
            Err(error) if previous.is_empty() => return Err(error),
            Err(_) => {}
        }
    }
    let mut seen = BTreeSet::new();
    threads.extend(previous.into_values());
    threads.retain(|thread| seen.insert(thread["id"].as_str().unwrap_or_default().to_owned()));
    threads.sort_by(|left, right| right["updatedAt"].as_str().cmp(&left["updatedAt"].as_str()));
    context.emit(json!({"type": "threads.updated", "threads": threads,
        "projectPath": path, "currentProjectFilterAvailable": path.is_some(), "archived": archived}))?;
    Ok(json!(threads))
}

/// Creates a conversation under a persisted primary workspace and keeps source policy in effect.
fn create(context: &Context, request: &Value, send: Option<&TurnSend>) -> io::Result<Value> {
    let source_id = required(request, "sourceId")?;
    let workspace_id = string(&request["workspaceId"]);
    let path = string(&request["projectPath"]);
    let mut database = native_profile::write_connection(&context.cache)?;
    let source = context.connect(Some(source_id), false, false, false)?;
    let reservation = Reservation::acquire(
        &mut database,
        source_id,
        path,
        workspace_id,
        None,
        Operation::Turn,
    )?;
    let thread = create_reserved(
        context,
        &source,
        reservation,
        string(&request["clientDraftId"]),
        send,
    )?;
    Ok(json!({"thread":thread,"turns":[]}))
}

/// Dispatches a reserved conversation and publishes its identity after the cache commit.
pub(crate) fn create_reserved(
    context: &Context,
    source: &Connected<'_>,
    mut reservation: Reservation<'_>,
    draft: Option<&str>,
    send: Option<&TurnSend>,
) -> io::Result<Value> {
    reservation.verify_source(source)?;
    require_directory(source, &reservation.workspace.path)?;
    let policy = WorktreePolicy::prepare(source, &reservation.workspace, true)?;
    let mut params = json!({
        "workingDirectory": reservation.workspace.path, "model": context.settings["defaultModel"],
        "experimentalRawEvents": false,
    });
    if let Some(policy) = &policy {
        policy.apply(&mut params, &reservation.workspace.path);
    }
    if let Some(send) = send {
        reservation.submit_chat(send, None)?;
    } else {
        reservation.submitting()?;
    }
    let reply = match source.call("opencodex/thread/start", params) {
        Ok(reply) => reply,
        Err(error) => {
            if let Some(send) = send.filter(|_| definitive_rejection(&error)) {
                reservation.reject_chat(send)?;
            }
            return Err(error);
        }
    };
    if let Some(policy) = &policy {
        policy.verify(&reply, &reservation.workspace.path, None)?;
    }
    let mut thread = mapping::thread(
        &cache_profile::read(&context.cache).map_err(io::Error::other)?,
        &reply["thread"],
        &source.source_id,
        &reply["model"],
        &reply["reasoningEffort"],
        false,
        false,
    );
    if reservation.workspace.discussion {
        thread["discussionEnvironmentId"] = json!(reservation.workspace.project_id);
    }
    reservation.created(&thread, send)?;
    let mut event = json!({"type": "thread.created", "thread": thread, "turns": []});
    if let Some(draft) = draft {
        event["clientDraftId"] = json!(draft);
    }
    context.emit(event)?;
    Ok(thread)
}

/// Starts a turn only after confirming durable ownership and an idle source thread.
fn start(
    context: &Context,
    request: &Value,
    send: Option<&TurnSend>,
    created_thread: Option<&str>,
) -> io::Result<Value> {
    let input = TurnInput::parse(request)?;
    if input.is_empty() {
        return Ok(
            json!({"threadId": request["threadId"].as_str().unwrap_or_default(), "turnId": ""}),
        );
    }
    let thread_id = match string(&request["threadId"]).or(created_thread) {
        Some(id) => id.to_owned(),
        None => required(&create(context, request, send)?["thread"], "id")?.to_owned(),
    };
    let mut database = native_profile::write_connection(&context.cache)?;
    let stored = native_profile::thread(&database, &thread_id)?;
    let source_id = thread_source(stored.as_ref(), string(&request["sourceId"]))?
        .ok_or_else(|| invalid("The conversation has no execution source."))?;
    let source = context.connect(Some(source_id), false, false, false)?;
    let mut reservation = Reservation::acquire(
        &mut database,
        source_id,
        string(&request["projectPath"]),
        string(&request["workspaceId"]),
        Some(&thread_id),
        Operation::Turn,
    )?;
    let (_, resumed) = prepare_turn(&source, &reservation, &thread_id)?;
    let input = input.prepare(&source)?;
    let effort = request["reasoningEffort"]
        .as_str()
        .or(context.settings["defaultReasoningEffort"].as_str());
    let mut params = json!({"threadId": thread_id, "workingDirectory": reservation.workspace.path,
        "input": input, "model": request["model"], "effort": effort, "serviceTier": request["serviceTier"]});
    if let Some(send) = send {
        reservation.submit_chat(send, Some(&thread_id))?;
        send.correlate(&mut params);
    } else {
        reservation.submitting()?;
    }
    let ticket =
        crate::native_traces::begin_turn(context, source_id, &thread_id, request, &params, resumed);
    let reply = match source.call("opencodex/turn/start", params) {
        Ok(reply) => reply,
        Err(error) => {
            crate::native_traces::end_turn(
                context,
                source_id,
                &thread_id,
                ticket,
                None,
                Some(&error),
            );
            if let Some(send) = send.filter(|_| definitive_rejection(&error)) {
                reservation.reject_chat(send)?;
            }
            return Err(error);
        }
    };
    crate::native_traces::end_turn(
        context,
        source_id,
        &thread_id,
        ticket,
        string(&reply["turn"]["id"]),
        None,
    );
    let turn = required(&reply["turn"], "id")?;
    reservation.acknowledge(turn, send)?;
    crate::native_usage::record_execution(
        &database,
        source_id,
        &thread_id,
        turn,
        &json!({"model":request["model"],"effort":effort,"serviceTier":request["serviceTier"]}),
        &reply["turn"],
    );
    Ok(json!({"threadId": thread_id, "turnId": turn}))
}

/// Starts review or compaction only in the conversation's reserved execution context.
fn maintain(context: &Context, request: &Value, operation: Operation) -> io::Result<Value> {
    let id = required(request, "threadId")?;
    let mut database = native_profile::write_connection(&context.cache)?;
    let cached = native_profile::thread(&database, id)?
        .ok_or_else(|| invalid("Synchronize the conversation before starting maintenance."))?;
    let source_id = required(&cached, "sourceId")?;
    let path = string(&request["projectPath"]);
    let reservation =
        Reservation::acquire(&mut database, source_id, path, None, Some(id), operation)?;
    let source = context.connect(Some(source_id), false, false, false)?;
    let (thread, _) = prepare_turn(&source, &reservation, id)?;
    if native_status(&thread) != "idle" || thread["canAcceptDirectInput"] != true {
        return Err(invalid(
            "Codex did not resume an idle conversation for maintenance.",
        ));
    }
    reservation.submitting()?;
    match operation {
        Operation::Review => {
            let result = source.call(
                "opencodex/review/start",
                json!({
                    "threadId":id,"target":{"type":"uncommittedChanges"},"delivery":"inline"
                }),
            )?;
            if result["reviewThreadId"] != id {
                return Err(invalid(
                    "Codex returned a different review conversation. Reconcile before retrying.",
                ));
            }
            reservation.acknowledge(required(&result["turn"], "id")?, None)?;
        }
        Operation::Compact => {
            source.call("opencodex/thread/compact/start", json!({"threadId":id}))?;
            reservation.acknowledge_compaction()?;
        }
        _ => unreachable!("checked maintenance operation"),
    }
    Ok(json!({"ok":true}))
}

/// Reloads and verifies the reserved worktree policy before a turn or its rollback.
pub(crate) fn prepare_turn(
    source: &Connected<'_>,
    reservation: &Reservation<'_>,
    id: &str,
) -> io::Result<(Value, bool)> {
    reservation.verify_source(source)?;
    let path = &reservation.workspace.path;
    require_directory(source, path)?;
    let policy = WorktreePolicy::prepare(source, &reservation.workspace, false)?;
    let (thread, resumed) = require_idle(
        source,
        id,
        path,
        policy.as_ref(),
        reservation.workspace.previous_thread_path.as_deref(),
    )?;
    // Keep the relocation evidence until the thread metadata also reflects the new CWD.
    if policy.is_some() && thread["cwd"].as_str() == Some(path.as_str()) {
        reservation.rebound(id)?;
    }
    Ok((thread, resumed))
}

/// Sends operations to the owning source using only validated thread and turn identities.
fn control(
    context: &Context,
    request: &Value,
    method: &str,
    send: Option<&TurnSend>,
) -> io::Result<Value> {
    let id = required(request, "threadId")?;
    let database = if send.is_some() {
        native_profile::write_connection(&context.cache)?
    } else {
        cache_profile::read(&context.cache).map_err(io::Error::other)?
    };
    let stored = native_profile::thread(&database, id)?;
    let source_id = thread_source(stored.as_ref(), string(&request["sourceId"]))?
        .ok_or_else(|| invalid("The conversation has no execution source."))?;
    let source = context.connect(Some(source_id), false, false, false)?;
    match method {
        "turn.interrupt" => {
            source.call(
                "opencodex/turn/interrupt",
                json!({"threadId": id, "turnId": required(request, "turnId")?}),
            )?;
            Ok(json!({"ok": true}))
        }
        "turn.steer" => {
            if context.settings["allowTurnSteering"] != true {
                return Err(invalid("Turn steering is disabled."));
            }
            let turn = required(request, "turnId")?;
            let input = TurnInput::parse(request)?.prepare(&source)?;
            if input.is_empty() {
                return Ok(json!({"threadId":id,"turnId":turn}));
            }
            let mut params = json!({"threadId":id,"expectedTurnId":turn,"input":input});
            if let Some(send) = send {
                source.verify_current(&database)?;
                send.dispatch(&database, source_id, Some(id), Some(turn), None)?;
                send.correlate(&mut params);
            }
            let ticket =
                crate::native_traces::begin_turn(context, source_id, id, request, &params, false);
            let response = match source.call("opencodex/turn/steer", params) {
                Ok(response) => response,
                Err(error) => {
                    crate::native_traces::end_turn(
                        context,
                        source_id,
                        id,
                        ticket,
                        None,
                        Some(&error),
                    );
                    if let Some(send) = send.filter(|_| definitive_rejection(&error)) {
                        send.rejected(&database)?;
                    }
                    return Err(error);
                }
            };
            let acknowledged = string(&response["turnId"]);
            if let Some(send) = send {
                if acknowledged != Some(turn) {
                    return Err(invalid("Codex did not confirm the requested steer turn."));
                }
                send.accepted(&database, turn)?;
            }
            let turn = acknowledged.unwrap_or(turn);
            crate::native_traces::end_turn(context, source_id, id, ticket, Some(turn), None);
            Ok(json!({"threadId":id,"turnId":turn}))
        }
        "threads.goal.read" | "threads.goal.set" | "threads.goal.clear" => {
            crate::native_thread_goals::execute(
                context,
                &database,
                &source,
                stored.as_ref(),
                request,
                method,
            )
        }
        _ => {
            let response = read_thread(&source, id)?;
            let status = native_status(&response["thread"]);
            Ok(
                json!({"threadId": id, "status": status, "isActive": (status != "unknown").then_some(status == "active"),
                "activeFlags": response["thread"]["status"]["activeFlags"].as_array().cloned().unwrap_or_default()}),
            )
        }
    }
}

/// Establishes that a persisted thread has loaded only in its reserved directory.
fn require_idle(
    source: &Connected<'_>,
    id: &str,
    path: &str,
    policy: Option<&WorktreePolicy>,
    previous: Option<&str>,
) -> io::Result<(Value, bool)> {
    let previous = policy.and(previous);
    let mut response = match read_thread(source, id) {
        Ok(response) => response,
        Err(error)
            if error.kind() == io::ErrorKind::InvalidInput
                && error.to_string().to_lowercase().contains("not found") =>
        {
            Value::Null
        }
        Err(error) => return Err(error),
    };
    let resumed =
        policy.is_some() || response.is_null() || native_status(&response["thread"]) == "notLoaded";
    if let Some(policy) = policy {
        let thread = &response["thread"];
        if !response.is_null()
            && (thread["id"] != id
                || !matches_thread_location(thread, path, previous)
                || !matches!(native_status(thread), "notLoaded" | "idle" | "systemError"))
        {
            return Err(invalid(
                "The workspace conversation is active or has a different identity.",
            ));
        }
        if previous.is_some() {
            crate::native_worktree_activity::unsubscribe(source, id)?;
        }
        let mut params = json!({"threadId":id,"workingDirectory":path,"excludeTurns":true});
        policy.apply(&mut params, path);
        response = source.call("opencodex/thread/resume", params)?;
        policy.verify(&response, path, previous)?;
    } else if resumed {
        response = source.call(
            "opencodex/thread/resume",
            json!({"threadId": id, "workingDirectory": path, "excludeTurns": true}),
        )?;
    }
    let thread = &response["thread"];
    if thread["id"].as_str() != Some(id) || !matches_thread_location(thread, path, previous) {
        return Err(invalid("Codex returned a different thread or workspace."));
    }
    if thread["canAcceptDirectInput"] == false
        || !matches!(native_status(thread), "idle" | "systemError")
    {
        return Err(invalid(
            "The conversation is active or its execution state is unavailable.",
        ));
    }
    Ok((thread.clone(), resumed))
}

/// Reads runtime metadata before operating on a thread.
pub(crate) fn read_thread(source: &Connected<'_>, id: &str) -> io::Result<Value> {
    source.call(
        "opencodex/thread/read",
        json!({"threadId": id, "includeTurns": false}),
    )
}

/// Normalizes the status values used by the workspace execution gate.
pub(crate) fn native_status(thread: &Value) -> &str {
    match thread["status"]
        .as_str()
        .or(thread["status"]["type"].as_str())
    {
        Some(status @ ("active" | "idle" | "notLoaded" | "systemError")) => status,
        _ => "unknown",
    }
}

/// Rejects source hints that conflict with an existing thread, including orphaned records.
pub(crate) fn thread_source<'a>(
    stored: Option<&'a Value>,
    requested: Option<&'a str>,
) -> io::Result<Option<&'a str>> {
    if let Some(thread) = stored {
        let owner = string(&thread["sourceId"]);
        if requested.is_some() && requested != owner {
            return Err(invalid(
                "Thread source conflicts with its persisted association.",
            ));
        }
        return Ok(owner);
    }
    Ok(requested)
}

/// Preserves local customization and the persisted physical context on catalog refresh.
pub(crate) fn merge_display(thread: &mut Value, stored: &Value) {
    for field in [
        "customTitle",
        "model",
        "reasoningEffort",
        "projectPath",
        "projectName",
        "discussionEnvironmentId",
    ] {
        if !stored[field].is_null() {
            thread[field] = stored[field].clone();
        }
    }
    if let Some(title) = string(&stored["customTitle"]) {
        thread["title"] = json!(title);
    }
}
