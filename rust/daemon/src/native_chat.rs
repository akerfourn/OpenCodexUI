use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::Path;

use serde_json::{Value, json};

use crate::application_wire::invalid;
use crate::native_profile::string;
use crate::native_runtime::{Connected, Context, required};
use crate::native_workspace::Reservation;
use crate::native_worktree_permissions::WorktreePolicy;
use crate::{cache_profile, native_chat_mapping as mapping, native_profile, native_workspace};

/// Owns the project chat operations behind the existing application request DTOs.
pub(crate) fn execute(context: &Context, request: &Value) -> io::Result<Value> {
    let method = request["type"].as_str().unwrap_or_default();
    match method {
        "threads.list" => list(context, request),
        "threads.create" => create(context, request),
        "threads.open" | "threads.readReadonly" => open(context, request),
        "threads.updateComposerSettings" => {
            let database = native_profile::write_connection(&context.cache)?;
            native_profile::composer(&database, required(request, "threadId")?, request)
        }
        "turn.start" => start(context, request),
        "turn.steer" | "turn.interrupt" | "threads.runtimeStatus.read" | "threads.goal.read" => {
            control(context, request, method)
        }
        _ => Err(invalid("Unknown native chat request.")),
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
                let cwd = path
                    .map(|path| native_profile::project_paths(&database, path, source_id))
                    .transpose()?;
                let mut cursor = Value::Null;
                let mut cursors = BTreeSet::new();
                loop {
                    let page = source.call(
                        "opencodex/threads/list",
                        json!({"pageSize": 100, "cursor": cursor,
                        "archived": archived, "searchTerm": search, "workingDirectories": cwd,
                        "sortBy": "updatedAt"}),
                    )?;
                    for row in page["threads"].as_array().into_iter().flatten() {
                        let Some(id) = string(&row["id"]) else {
                            continue;
                        };
                        if row["parentThreadId"].is_string() || !row["subAgentSource"].is_null() {
                            continue;
                        }
                        let mut thread = mapping::thread(
                            &database,
                            row,
                            source_id,
                            &Value::Null,
                            &Value::Null,
                            archived,
                            true,
                        );
                        if let Some(stored) = previous.remove(id) {
                            merge_display(&mut thread, &stored);
                        }
                        threads.push(thread);
                    }
                    cursor = page["nextCursor"].clone();
                    if cursor.is_null() {
                        break;
                    }
                    if !cursors.insert(cursor.to_string()) {
                        return Err(invalid("Codex repeated a conversation catalogue cursor."));
                    }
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
fn create(context: &Context, request: &Value) -> io::Result<Value> {
    let source_id = required(request, "sourceId")?;
    let workspace_id = string(&request["workspaceId"]);
    let path = string(&request["projectPath"]);
    let mut database = native_profile::write_connection(&context.cache)?;
    let source = context.connect(Some(source_id), false, false, false)?;
    let reservation = Reservation::acquire(&mut database, source_id, path, workspace_id, None)?;
    require_directory(&reservation.workspace.path)?;
    let policy = WorktreePolicy::prepare(&source, &reservation.workspace, true)?;
    let mut params = json!({
        "workingDirectory": reservation.workspace.path, "model": context.settings["defaultModel"],
        "experimentalRawEvents": false,
    });
    if let Some(policy) = &policy {
        policy.apply(&mut params, &reservation.workspace.path);
    }
    reservation.submitting()?;
    let reply = source.call("opencodex/thread/start", params)?;
    if let Some(policy) = &policy {
        policy.verify(&reply, &reservation.workspace.path)?;
    }
    let thread = mapping::thread(
        &cache_profile::read(&context.cache).map_err(io::Error::other)?,
        &reply["thread"],
        source_id,
        &reply["model"],
        &reply["reasoningEffort"],
        false,
        false,
    );
    reservation.created(&thread)?;
    let mut event = json!({"type": "thread.created", "thread": thread, "turns": []});
    if let Some(draft) = string(&request["clientDraftId"]) {
        event["clientDraftId"] = json!(draft);
    }
    context.emit(event)?;
    Ok(json!({"thread": thread, "turns": []}))
}

/// Restores live history when available and keeps persisted or orphaned conversations readable.
fn open(context: &Context, request: &Value) -> io::Result<Value> {
    let id = required(request, "threadId")?;
    let mut database = native_profile::write_connection(&context.cache)?;
    let stored = native_profile::thread(&database, id)?;
    let requested = string(&request["sourceId"]);
    let source_id = thread_source(stored.as_ref(), requested)?;
    let cached = native_profile::turns(&database, id)?;
    let mut thread = stored.clone();
    let mut raw = cached;
    if let Some(source_id) = source_id {
        let result = context
            .connect(Some(source_id), false, false, false)
            .and_then(|source| {
                source.call(
                    "opencodex/thread/read",
                    json!({"threadId": id, "includeTurns": true}),
                )
            });
        match result {
            Ok(response) => {
                if response["thread"]["id"].as_str() != Some(id) {
                    return Err(invalid("Codex returned a different thread."));
                }
                let mut live = mapping::thread(
                    &database,
                    &response["thread"],
                    source_id,
                    &Value::Null,
                    &Value::Null,
                    stored
                        .as_ref()
                        .is_some_and(|thread| thread["isArchived"] == true),
                    false,
                );
                if let Some(stored) = &stored {
                    merge_display(&mut live, stored);
                }
                if let Some(path) = string(&response["thread"]["cwd"])
                    && live["projectPath"].as_str() == Some(path)
                    && let Ok(workspace) = native_workspace::execution(
                        &database,
                        source_id,
                        Some(path),
                        None,
                        stored.as_ref().map(|_| id),
                    )
                {
                    native_profile::write_thread(&database, &workspace, &live)?;
                }
                if let Some(turns) = response["thread"]["turns"].as_array() {
                    if stored.is_some() || native_profile::thread(&database, id)?.is_some() {
                        native_profile::save_turns(&mut database, id, source_id, turns)?;
                        raw = native_profile::turns(&database, id)?;
                    } else {
                        raw = turns.iter().cloned().map(strip_untrusted_context).collect();
                    }
                }
                thread = Some(live);
            }
            Err(error) if thread.is_none() => return Err(error),
            Err(_) => {}
        }
    }
    let thread = thread.ok_or_else(|| invalid("The thread is unavailable."))?;
    let turns = mapping::turns(&database, id, &raw);
    if request["type"] == "threads.open" {
        context.emit(json!({"type": "thread.opened", "thread": thread, "turns": turns, "hasMoreOlderMessages": false}))?;
    }
    Ok(json!({"thread": thread, "turns": turns}))
}

/// Starts a turn only after confirming durable ownership and an idle source thread.
fn start(context: &Context, request: &Value) -> io::Result<Value> {
    let input = turn_input(request)?;
    if input.is_empty() {
        return Ok(
            json!({"threadId": request["threadId"].as_str().unwrap_or_default(), "turnId": ""}),
        );
    }
    let thread_id = match string(&request["threadId"]) {
        Some(id) => id.to_owned(),
        None => required(&create(context, request)?["thread"], "id")?.to_owned(),
    };
    let mut database = native_profile::write_connection(&context.cache)?;
    let stored = native_profile::thread(&database, &thread_id)?;
    let source_id = thread_source(stored.as_ref(), string(&request["sourceId"]))?
        .ok_or_else(|| invalid("The conversation has no execution source."))?;
    let source = context.connect(Some(source_id), false, false, false)?;
    let reservation = Reservation::acquire(
        &mut database,
        source_id,
        string(&request["projectPath"]),
        string(&request["workspaceId"]),
        Some(&thread_id),
    )?;
    let path = &reservation.workspace.path;
    require_directory(path)?;
    let policy = WorktreePolicy::prepare(&source, &reservation.workspace, false)?;
    require_idle(
        &source,
        &thread_id,
        path,
        policy.as_ref(),
        reservation.workspace.previous_thread_path.as_deref(),
    )?;
    if policy.is_some() {
        reservation.rebound(&thread_id)?;
    }
    reservation.submitting()?;
    let effort = request["reasoningEffort"]
        .as_str()
        .or(context.settings["defaultReasoningEffort"].as_str());
    let reply = source.call("opencodex/turn/start", json!({"threadId": thread_id, "workingDirectory": path,
        "input": input, "model": request["model"], "effort": effort, "serviceTier": request["serviceTier"]}))?;
    let turn = required(&reply["turn"], "id")?;
    reservation.acknowledge(turn)?;
    Ok(json!({"threadId": thread_id, "turnId": turn}))
}

/// Sends operations to the owning source using only validated thread and turn identities.
fn control(context: &Context, request: &Value, method: &str) -> io::Result<Value> {
    let id = required(request, "threadId")?;
    let database = cache_profile::read(&context.cache).map_err(io::Error::other)?;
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
            let input = turn_input(request)?;
            source.call("opencodex/turn/steer", json!({"threadId": id, "expectedTurnId": required(request, "turnId")?, "input": input}))
        }
        "threads.goal.read" => {
            let result = source.call("opencodex/thread/goal/get", json!({"threadId": id}))?;
            Ok(result["goal"].clone())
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
) -> io::Result<()> {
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
    if let Some(policy) = policy {
        let thread = &response["thread"];
        if !response.is_null()
            && (thread["id"] != id
                || (thread["cwd"] != path
                    && !previous.is_some_and(|previous| thread["cwd"] == previous))
                || !matches!(native_status(thread), "notLoaded" | "idle" | "systemError"))
        {
            return Err(invalid(
                "The workspace conversation is active or has a different identity.",
            ));
        }
        let mut params = json!({"threadId":id,"workingDirectory":path,"excludeTurns":true});
        policy.apply(&mut params, path);
        response = source.call("opencodex/thread/resume", params)?;
        policy.verify(&response, path)?;
    } else if response.is_null() || native_status(&response["thread"]) == "notLoaded" {
        response = source.call(
            "opencodex/thread/resume",
            json!({"threadId": id, "workingDirectory": path, "excludeTurns": true}),
        )?;
    }
    let thread = &response["thread"];
    if thread["id"].as_str() != Some(id) || thread["cwd"].as_str() != Some(path) {
        return Err(invalid("Codex returned a different thread or workspace."));
    }
    if thread["canAcceptDirectInput"] == false
        || !matches!(native_status(thread), "idle" | "systemError")
    {
        return Err(invalid(
            "The conversation is active or its execution state is unavailable.",
        ));
    }
    Ok(())
}

/// Reads runtime metadata before operating on a thread.
fn read_thread(source: &Connected<'_>, id: &str) -> io::Result<Value> {
    source.call(
        "opencodex/thread/read",
        json!({"threadId": id, "includeTurns": false}),
    )
}

/// Normalizes the status values used by the workspace execution gate.
fn native_status(thread: &Value) -> &str {
    match thread["status"]
        .as_str()
        .or(thread["status"]["type"].as_str())
    {
        Some(status @ ("active" | "idle" | "notLoaded" | "systemError")) => status,
        _ => "unknown",
    }
}

/// Rejects source hints that conflict with an existing thread, including orphaned records.
fn thread_source<'a>(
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
fn merge_display(thread: &mut Value, stored: &Value) {
    for field in [
        "customTitle",
        "model",
        "reasoningEffort",
        "projectPath",
        "projectName",
    ] {
        if !stored[field].is_null() {
            thread[field] = stored[field].clone();
        }
    }
    if let Some(title) = string(&stored["customTitle"]) {
        thread["title"] = json!(title);
    }
}

/// Adapts composer text, skills and images while refusing attachments that require the staged-file importer.
fn turn_input(request: &Value) -> io::Result<Vec<Value>> {
    let mut input = Vec::new();
    if let Some(text) = request["text"]
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        input.push(json!({"type": "text", "text": text, "textElements": []}));
    }
    for reference in request["references"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|entry| entry["type"] == "skill")
    {
        input.push(json!({"type": "skill", "name": required(reference, "name")?, "path": required(reference, "path")?}));
    }
    for attachment in request["attachments"].as_array().into_iter().flatten() {
        if attachment["kind"] != "image" {
            return Err(invalid(
                "File attachments require the compatibility importer.",
            ));
        }
        let value = required(attachment, "value")?;
        let item = match attachment["source"].as_str() {
            Some("dataUrl") => json!({"type": "image", "url": value}),
            Some("localPath") => json!({"type": "imageFile", "path": value}),
            _ => return Err(invalid("Unsupported image attachment source.")),
        };
        input.push(item);
    }
    Ok(input)
}

/// Never trusts permission or workspace metadata embedded in an engine history payload.
fn strip_untrusted_context(mut turn: Value) -> Value {
    if let Some(fields) = turn.as_object_mut() {
        fields.remove("openCodexUiWorkspace");
    }
    turn
}

/// Fails before submission if the persisted local directory is unavailable.
fn require_directory(path: &str) -> io::Result<()> {
    if !Path::new(path).is_dir() {
        return Err(invalid("The project workspace directory is unavailable."));
    }
    Ok(())
}
