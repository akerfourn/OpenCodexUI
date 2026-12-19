use std::collections::BTreeSet;
use std::io;

use rusqlite::{Connection, TransactionBehavior, named_params};
use serde_json::{Value, json};

use crate::application_wire::invalid;
use crate::native_chat::merge_display;
use crate::native_chat_catalog::list_entries;
use crate::native_chat_mapping as mapping;
use crate::native_profile::{self, string};
use crate::native_runtime::{Context, required};

mod collaboration;

pub(crate) use collaboration::suppress;

/// Lists descendants from the selected engine, or the shared cache if its source is unavailable.
pub(crate) fn list(context: &Context, request: &Value) -> io::Result<Value> {
    let root = required(request, "parentThreadId")?;
    let source = if request["sourceId"].is_null() {
        None
    } else {
        Some(required(request, "sourceId")?)
    };
    let mut db = native_profile::write_connection(&context.cache)?;
    verify_root(&db, root, source)?;
    let failure = if let Some(source) = source {
        match refresh(context, &mut db, root, source) {
            Ok(threads) => return Ok(json!(threads)),
            Err(error) => Some(error),
        }
    } else {
        None
    };
    verify_root(&db, root, source)?;
    let cached = native_profile::descendants(&db, root, source)?;
    if let Some(error) = failure
        && cached.is_empty()
    {
        return Err(error);
    }
    Ok(json!(cached))
}

/// Persists one explicit live discovery before notifying the desktop.
pub(crate) fn discover(db: &mut Connection, notice: &Value) -> io::Result<Value> {
    let source = required(notice, "sourceId")?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(io::Error::other)?;
    let mut thread = mapping::thread(
        &tx,
        &notice["thread"],
        source,
        &Value::Null,
        &Value::Null,
        false,
        true,
    );
    if !store(&tx, &mut thread, source)? {
        return Ok(Value::Null);
    }
    tx.commit().map_err(io::Error::other)?;
    Ok(json!({"type":"thread.discovered","thread":thread}))
}

/// Refreshes the indexed tree from Codex without trusting a thread from another source.
fn refresh(
    context: &Context,
    db: &mut Connection,
    root: &str,
    source: &str,
) -> io::Result<Vec<Value>> {
    let client = context.connect(Some(source), false, false, false)?;
    let rows = list_entries(
        &client,
        json!({
            "ancestorThreadId":root,"sortBy":"updatedAt","sortDirection":"desc",
            "sourceKinds":["subAgent","subAgentReview","subAgentCompact","subAgentThreadSpawn","subAgentOther"]
        }),
    )?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(io::Error::other)?;
    client.verify_current(&tx)?;
    verify_root(&tx, root, Some(source))?;
    let mut threads = Vec::new();
    let mut events = Vec::new();
    let mut seen = BTreeSet::new();
    for row in rows {
        let Some(id) = string(&row["id"]).filter(|id| *id != root && seen.insert(id.to_string()))
        else {
            continue;
        };
        let mut thread =
            mapping::thread(&tx, &row, source, &Value::Null, &Value::Null, false, true);
        if store(&tx, &mut thread, source)? {
            if let Some(event) = collaboration::record(&tx, source, id, &thread)? {
                events.push(event);
            }
            threads.push(thread);
        }
    }
    tx.commit().map_err(io::Error::other)?;
    for event in events {
        context.emit(json!({"type":"collaboration.updated","sourceId":source,"event":event}))?;
    }
    Ok(threads)
}

/// Rejects source hints that conflict with an indexed root, including orphaned roots.
fn verify_root(db: &Connection, root: &str, source: Option<&str>) -> io::Result<()> {
    if native_profile::thread(db, root)?
        .as_ref()
        .is_some_and(|thread| string(&thread["sourceId"]) != source)
    {
        return Err(invalid("The sub-agent tree belongs to a different source."));
    }
    Ok(())
}

/// Adds readonly descendant metadata without assigning or changing an execution workspace.
pub(crate) fn store(db: &Connection, thread: &mut Value, source: &str) -> io::Result<bool> {
    let Some(id) = string(&thread["id"]) else {
        return Ok(false);
    };
    let Some(parent) = string(&thread["parentThreadId"]).filter(|parent| *parent != id) else {
        return Ok(false);
    };
    if native_profile::thread(db, parent)?
        .as_ref()
        .is_some_and(|parent| parent["sourceId"] != source)
    {
        return Ok(false);
    }
    let cached = native_profile::thread(db, id)?;
    let subagent = thread
        .get("subAgentSource")
        .filter(|value| !value.is_null())
        .map(Value::to_string);
    let changes = db.execute(
        "INSERT INTO threads (id,source_id,parent_thread_id,cwd,codex_title,title,preview,status,
            updated_at,session_id,branch_name,thread_source,agent_nickname,agent_role,sub_agent_source_json)
        SELECT :id,:source,:parent,:cwd,:codexTitle,:title,:preview,:status,
            :updated,:session,:branch,:kind,:nickname,:role,:subagent
        WHERE EXISTS(SELECT 1 FROM sources WHERE id=:source)
        ON CONFLICT(id) DO UPDATE SET
            parent_thread_id=excluded.parent_thread_id,cwd=COALESCE(threads.cwd,excluded.cwd),
            codex_title=excluded.codex_title,title=COALESCE(NULLIF(threads.custom_title,''),excluded.title),
            preview=excluded.preview,status=COALESCE(excluded.status,threads.status),
            updated_at=MAX(COALESCE(threads.updated_at,''),COALESCE(excluded.updated_at,'')),
            session_id=COALESCE(excluded.session_id,threads.session_id),branch_name=excluded.branch_name,
            thread_source=COALESCE(excluded.thread_source,threads.thread_source),
            agent_nickname=COALESCE(excluded.agent_nickname,threads.agent_nickname),
            agent_role=COALESCE(excluded.agent_role,threads.agent_role),
            sub_agent_source_json=COALESCE(excluded.sub_agent_source_json,threads.sub_agent_source_json)
        WHERE threads.source_id IS excluded.source_id AND (threads.parent_thread_id=excluded.parent_thread_id
            OR (threads.parent_thread_id IS NULL AND (threads.sub_agent_source_json IS NOT NULL
                OR threads.thread_source LIKE 'subAgent%')))",
        named_params! {":id":id, ":source":source, ":parent":parent, ":cwd":string(&thread["projectPath"]),
          ":codexTitle":thread["codexTitle"].as_str().unwrap_or_default(), ":title":thread["title"].as_str().unwrap_or_default(),
          ":preview":thread["preview"].as_str(), ":status":string(&thread["status"]), ":updated":string(&thread["updatedAt"]),
          ":session":string(&thread["sessionId"]), ":branch":string(&thread["branchName"]), ":kind":string(&thread["threadSource"]),
          ":nickname":string(&thread["agentNickname"]), ":role":string(&thread["agentRole"]), ":subagent":subagent},
    ).map_err(io::Error::other)?;
    if changes == 0 {
        return Ok(false);
    }
    if let Some(cached) = &cached {
        merge_display(thread, cached);
        thread["isArchived"] = cached["isArchived"].clone();
    }
    Ok(true)
}
