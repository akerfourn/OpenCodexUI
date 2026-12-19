use std::collections::BTreeMap;
use std::io;
use std::path::Path;

use rusqlite::{Connection, TransactionBehavior};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::application_catalog::{project_by_id, read_discussion_environments};
use crate::application_wire::invalid;
use crate::native_profile::{self, string, write_connection};
use crate::native_runtime::{Connected, Context, required};
use crate::native_workspace::{self, Reservation};
use crate::native_worktree_activity::{discussion_guard, source_guard};
use crate::source_paths::{SourcePaths, join_posix, normalize_posix};

mod recovery;
mod storage;

pub(crate) use recovery::reconcile;
pub(crate) use storage::{confirm, owns_path};

/// Owns the personal conversation setup routes, including offline listing and cancellation.
pub(crate) fn execute(context: &Context, request: &Value, method: &str) -> io::Result<Value> {
    let mut db = write_connection(&context.cache)?;
    match method {
        "discussions.list" => list(&mut db, request["archived"] == true),
        "discussions.create" => create(context, &mut db, request),
        "discussions.cancelCreation" => cancel(context, &mut db, request),
        _ => Err(invalid("Unknown discussion request.")),
    }
}

/// Lists existing personal conversations and unresolved drafts without reconnecting their sources.
fn list(db: &mut Connection, archived: bool) -> io::Result<Value> {
    let tx = db.transaction().map_err(io::Error::other)?;
    let environments: BTreeMap<_, _> = storage::environments(&tx)?
        .into_iter()
        .map(|record| (record.id.clone(), record))
        .collect();
    let mut by_environment: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for thread in native_profile::discussion_threads(&tx, None, Some(archived))? {
        if let Some(environment) = string(&thread["discussionEnvironmentId"]) {
            by_environment
                .entry(environment.into())
                .or_default()
                .push(thread);
        }
    }
    let catalogue = read_discussion_environments(&tx).map_err(io::Error::other)?;
    let mut result = Vec::new();
    for environment in catalogue.as_array().into_iter().flatten() {
        let id = required(environment, "id")?;
        let Some(record) = environments.get(id) else {
            continue;
        };
        let draft = record.key.as_deref().and_then(draft_from_key);
        if !archived
            && record.thread.is_none()
            && !record.cancelled
            && let Some(draft) = draft
        {
            result.push(json!({"environment":environment,"threads":[],"pendingCreation":{"clientDraftId":draft}}));
        } else if let Some(threads) = by_environment.remove(id) {
            result.push(json!({"environment":environment,"threads":threads}));
        }
    }
    Ok(json!(result))
}

/// Binds the first native conversation once, reusing an existing reply or verifying an uncertain one.
fn create(context: &Context, db: &mut Connection, request: &Value) -> io::Result<Value> {
    let source = required(request, "sourceId")?;
    let draft = required(request, "clientDraftId")?;
    let token = draft_token(draft)
        .ok_or_else(|| invalid("Discussion creation requires a valid local draft identifier."))?;
    let key = format!("{source}:{draft}");
    let _draft_guard = discussion_guard(context, &key, true)?;
    let _source_guard = source_guard(context, source, false)?;
    let client = context.connect(Some(source), false, false, false)?;
    let path = draft_directory(&client, token)?;
    let environment = storage::allocate(db, &client, &path, &key)?;
    let primary = storage::primary(db, &environment)?;
    let thread = if let Some(id) = &environment.thread {
        let thread = native_profile::thread(db, id)?
            .filter(|thread| thread["isArchived"] == false && thread["discussionEnvironmentId"] == environment.id)
            .ok_or_else(|| invalid("This discussion was removed or archived. Start a new discussion or restore it from the archive."))?;
        native_workspace::execution(db, source, Some(&path), Some(&primary), Some(id))?;
        thread
    } else {
        create_pending(context, db, &client, &environment, &primary, &key, draft)?
    };
    let environment = project_by_id(db, &environment.id)
        .map_err(io::Error::other)?
        .ok_or_else(|| invalid("Discussion setup no longer exists."))?;
    Ok(json!({"environment":environment,"threads":[thread]}))
}

/// Completes a pending draft using only its primary workspace and known engine evidence.
fn create_pending(
    context: &Context,
    db: &mut Connection,
    client: &Connected<'_>,
    environment: &storage::Environment,
    primary: &str,
    key: &str,
    draft: &str,
) -> io::Result<Value> {
    let path = &environment.path;
    let workspace =
        native_workspace::discussion_workspace(db, &client.source_id, path, primary, key)?;
    if let Some(pending) = recovery::pending(db, &workspace)? {
        if pending.preparing {
            recovery::release(db, &workspace, &pending)?;
        } else {
            return recovery::recover(db, client, &workspace, key, &pending);
        }
    }
    let threads = native_profile::discussion_threads(db, Some(&environment.id), None)?;
    match threads.as_slice() {
        [thread] if thread["isArchived"] == false => {
            let tx = db
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(io::Error::other)?;
            client.verify_current(&tx)?;
            confirm(&tx, &workspace, thread)?;
            tx.commit().map_err(io::Error::other)?;
            return Ok(thread.clone());
        }
        [] => {}
        _ => {
            return Err(invalid(
                "Discussion setup has an archived or ambiguous native identity; reconcile it before retrying.",
            ));
        }
    }
    let reservation = Reservation::acquire_discussion(db, &client.source_id, path, primary, key)?;
    reservation.verify_source(client)?;
    client.call(
        "opencodex/fs/createDirectory",
        json!({"path":path,"recursive":true}),
    )?;
    crate::native_chat::create_reserved(context, client, reservation, Some(draft))
}

/// Refuses to abandon a draft that another native application is actively allocating.
fn cancel(context: &Context, db: &mut Connection, request: &Value) -> io::Result<Value> {
    let id = required(request, "environmentId")?;
    let source = match request.get("sourceId") {
        Some(Value::Null) => None,
        Some(value) => {
            Some(string(value).ok_or_else(|| invalid("Expected a discussion source identity."))?)
        }
        None => return Err(invalid("Expected a discussion source identity.")),
    };
    let environment = storage::environment(db, id)?;
    let _guard = discussion_guard(context, environment.key.as_deref().unwrap_or(id), false)?;
    storage::cancel(db, id, source)
}

/// Builds the managed directory in the same path namespace as the selected app-server.
fn draft_directory(client: &Connected<'_>, token: &str) -> io::Result<String> {
    let home = client.codex_home()?;
    client.paths.validate(home)?;
    match client.paths {
        SourcePaths::Host => crate::native_git_worktrees::lexical_absolute(
            &Path::new(home)
                .join("opencodex-ui")
                .join("discussions")
                .join(token),
        ),
        SourcePaths::Posix => normalize_posix(&join_posix(
            home,
            &format!("opencodex-ui/discussions/{token}"),
        )),
    }
}

/// Validates the renderer's draft UUID before including it in a source path.
fn draft_token(draft: &str) -> Option<&str> {
    let (prefix, token) = draft.split_at_checked(6)?;
    (prefix.eq_ignore_ascii_case("draft:") && token.len() == 36 && Uuid::parse_str(token).is_ok())
        .then_some(token)
}

/// Reads the original renderer token from legacy keys, including keys with colons in the source ID.
fn draft_from_key(key: &str) -> Option<&str> {
    let (source, draft) = key.split_at_checked(key.len().checked_sub(42)?)?;
    (source.ends_with(':') && draft_token(draft).is_some()).then_some(draft)
}
