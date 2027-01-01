use std::io;
use std::path::Path;
use std::sync::Arc;

use opencodex_remote_protocol::{ChatOutcome, ChatRead};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::application_wire::invalid;
use crate::native_runtime::{Context, read_active_turn, resume_live_thread};
use crate::{cache_profile, native_chat_history};

use super::credentials::{ProjectGrant, SharedProjects};

const THREADS_PER_PAGE: u32 = 50;

/// Carries a read and the immutable grants of the socket that admitted it.
#[derive(Clone)]
pub(crate) struct ReadCall {
    pub read: ChatRead,
    pub shares: Arc<SharedProjects>,
    pub reply: mpsc::Sender<ChatOutcome>,
}

/// Resolves a desktop-selected project to its existing source and creation identity.
pub fn project_grant(cache: &Path, id: &str) -> io::Result<ProjectGrant> {
    let database = cache_profile::read(cache).map_err(io::Error::other)?;
    database
        .query_row(
            "SELECT source_id, created_at FROM projects WHERE id=?1 AND source_id IS NOT NULL",
            [id],
            |row| {
                Ok(ProjectGrant {
                    source_id: row.get(0)?,
                    created_at: row.get(1)?,
                })
            },
        )
        .optional()
        .map_err(io::Error::other)?
        .ok_or_else(|| invalid("Choose a project with an assigned source."))
}

/// Reports only grants that still refer to the current project records.
pub fn shared_project_ids<'a>(cache: &Path, shares: &'a SharedProjects) -> Vec<&'a str> {
    if shares.is_empty() {
        return Vec::new();
    }
    let Ok(database) = cache_profile::read(cache) else {
        return Vec::new();
    };
    shares
        .iter()
        .filter_map(|(id, grant)| {
            project_name(&database, id, grant)
                .ok()
                .flatten()
                .map(|_| id.as_str())
        })
        .collect()
}

impl ReadCall {
    /// Returns only public operation states and strips workspace internals from the transcript.
    pub fn read(&self, context: &Context) -> ChatOutcome {
        match self.execute(context) {
            Ok(Some(data)) => ChatOutcome::Read(data),
            Ok(None) => ChatOutcome::Missing,
            Err(_) => ChatOutcome::Unavailable,
        }
    }

    /// Restricts the request to a shared project and checks ownership again before returning.
    fn execute(&self, context: &Context) -> io::Result<Option<Value>> {
        let database = cache_profile::read(&context.cache).map_err(io::Error::other)?;
        let (project_id, thread_id) = match &self.read {
            ChatRead::Projects => return projects(&database, &self.shares).map(Some),
            ChatRead::Threads { project_id, .. } => (project_id, None),
            ChatRead::Open {
                project_id,
                thread_id,
            }
            | ChatRead::Older {
                project_id,
                thread_id,
                ..
            }
            | ChatRead::Follow {
                project_id,
                thread_id,
                ..
            } => (project_id, Some(thread_id.as_str())),
        };
        let Some(grant) = self.shares.get(project_id) else {
            return Ok(None);
        };
        let Some(project_label) = project_name(&database, project_id, grant)? else {
            return Ok(None);
        };
        let Some(thread_id) = thread_id else {
            let ChatRead::Threads { offset, .. } = &self.read else {
                return Ok(None);
            };
            let mut list = threads(&database, project_id, grant, offset.unwrap_or_default())?;
            list["projectName"] = json!(project_label);
            return Ok(Some(list));
        };
        let Some(title) = thread_title(&database, project_id, grant, thread_id)? else {
            return Ok(None);
        };
        let mut target = json!({"sourceId":grant.source_id,"threadId":thread_id});
        let result = match &self.read {
            ChatRead::Open { .. } => {
                let page = native_chat_history::read_page(context, &target)?;
                let active = read_active_turn(context, &target)?;
                let mut opened = open(&page, &active);
                opened["title"] = json!(title);
                opened
            }
            ChatRead::Older { cursor, .. } => {
                target["cursor"] = json!(cursor);
                history(&native_chat_history::read_page(context, &target)?)
            }
            ChatRead::Follow { after, .. } => {
                target["after"] = json!(after);
                follow(&resume_live_thread(context, &target)?)
            }
            _ => return Ok(None),
        };
        Ok(thread_title(&database, project_id, grant, thread_id)?.map(|_| result))
    }
}

/// Reads the local catalogue for the approved project identities.
fn projects(database: &Connection, shares: &SharedProjects) -> io::Result<Value> {
    let mut projects = Vec::new();
    for (id, grant) in shares {
        if let Some(name) = project_name(database, id, grant)? {
            projects.push((name, id));
        }
    }
    projects.sort_unstable();
    Ok(json!(
        projects
            .into_iter()
            .map(|(name, id)| json!({"id":id,"name":name}))
            .collect::<Vec<_>>()
    ))
}

/// Reads only display metadata for a project that still matches its grant.
fn project_name(
    database: &Connection,
    id: &str,
    grant: &ProjectGrant,
) -> io::Result<Option<String>> {
    database
        .query_row(
            "SELECT COALESCE(NULLIF(display_name, ''), default_name) FROM projects
         WHERE id=?1 AND source_id=?2 AND created_at=?3",
            params![id, grant.source_id, grant.created_at],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(io::Error::other)
}

/// Lists existing indexed conversations without publishing a desktop selection event.
fn threads(
    database: &Connection,
    project: &str,
    grant: &ProjectGrant,
    offset: u32,
) -> io::Result<Value> {
    let mut statement = database
        .prepare(
            "SELECT t.id, t.title FROM threads t JOIN projects p ON t.project_id=p.id
         WHERE p.id=?1 AND p.source_id=?2 AND p.created_at=?3 AND t.source_id=p.source_id
           AND t.is_archived=0 AND t.parent_thread_id IS NULL AND t.sub_agent_source_json IS NULL
         ORDER BY t.updated_at DESC, t.id LIMIT ?4 OFFSET ?5",
        )
        .map_err(io::Error::other)?;
    let rows = statement
        .query_map(
            params![
                project,
                grant.source_id,
                grant.created_at,
                THREADS_PER_PAGE + 1,
                offset
            ],
            |row| Ok(json!({"id":row.get::<_, String>(0)?,"title":row.get::<_, String>(1)?})),
        )
        .map_err(io::Error::other)?;
    let mut rows = rows
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(io::Error::other)?;
    let mut next = None;
    if rows.len() > THREADS_PER_PAGE as usize {
        rows.pop();
        next = offset.checked_add(THREADS_PER_PAGE);
    }
    Ok(json!({"threads":rows,"nextOffset":next}))
}

/// Ties a remote conversation to the same explicit project and source as the local grant.
fn thread_title(
    database: &Connection,
    project: &str,
    grant: &ProjectGrant,
    thread: &str,
) -> io::Result<Option<String>> {
    database.query_row(
        "SELECT t.title FROM threads t JOIN projects p ON t.project_id=p.id
         WHERE t.id=?1 AND p.id=?2 AND p.source_id=?3 AND p.created_at=?4 AND t.source_id=p.source_id
           AND t.is_archived=0 AND t.parent_thread_id IS NULL AND t.sub_agent_source_json IS NULL",
        params![thread, project, grant.source_id, grant.created_at],
        |row| row.get(0),
    ).optional().map_err(io::Error::other)
}

/// Returns the historical page with the active state tied to its replay position.
fn open(page: &Value, active: &Value) -> Value {
    json!({"kind":"snapshot","history":history(page),"snapshot":{
        "turn":turn(&active["turn"]),
        "recentCompletedTurn":turn(&active["recentCompletedTurn"]),
        "position":active["position"],
        "pendingApprovals":active["pendingApprovals"].as_array().into_iter().flatten()
            .filter_map(|approval| approval["id"].as_str()).collect::<Vec<_>>()
    }})
}

/// Omits tool output, attachments, and execution metadata from historical pages.
fn history(page: &Value) -> Value {
    let turns = page["turns"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(turn)
        .collect::<Vec<_>>();
    json!({"turns":turns,"nextCursor":page["nextCursor"]})
}

/// Preserves replay alignment even when a local activity is outside the web projection.
fn follow(reply: &Value) -> Value {
    if reply["kind"] == "snapshot" {
        return open(&reply["history"], &reply["snapshot"]);
    }
    let events = reply["events"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|event| json!({"position":event["position"],"change":change(&event["change"])}))
        .collect::<Vec<_>>();
    json!({"kind":"replay","events":events})
}

/// Limits live updates to transcript changes or approval status.
fn change(change: &Value) -> Option<Value> {
    let kind = change["kind"].as_str()?;
    let value = match kind {
        "started" | "completed" => json!({"kind":kind,"turn":turn(&change["turn"])?}),
        "item" => json!({"kind":kind,"turnId":change["turnId"],"item":item(&change["item"])?}),
        "text" => {
            json!({"kind":kind,"turnId":change["turnId"],"itemId":change["itemId"],"delta":change["delta"]})
        }
        "approval" => json!({"kind":kind,"approvalId":change["approval"]["id"].as_str()?}),
        "approvalResolved" => json!({"kind":kind,"approvalId":change["approvalId"].as_str()?}),
        "closed" => json!({"kind":kind}),
        _ => return None,
    };
    Some(value)
}

/// Retains the shared state and user-visible text of a turn.
fn turn(turn: &Value) -> Option<Value> {
    let id = turn["id"].as_str()?;
    let items = turn["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(item)
        .collect::<Vec<_>>();
    Some(json!({"id":id,"status":turn["status"],"items":items}))
}

/// Exposes user messages, assistant messages, and model-provided summaries.
fn item(item: &Value) -> Option<Value> {
    let role = match item["role"].as_str()? {
        role @ ("user" | "assistant") => role,
        "activity" if item["kind"] == "reasoning" => "reasoning",
        _ => return None,
    };
    Some(json!({"id":item["id"].as_str()?,"role":role,"content":item["content"].as_str()?}))
}
