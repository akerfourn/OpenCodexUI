use std::io;
use std::sync::Arc;

use opencodex_remote_protocol::{ChatOutcome, ChatRead};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::native_runtime::{Context, read_active_turn, resume_live_thread};
use crate::{cache_profile, native_chat_history};

use super::command_details;
use super::sharing::{ProjectGrant, ProjectSharing};
use super::transcript;

const THREADS_PER_PAGE: u32 = 50;

/// Carries a read and the immutable grants of the socket that admitted it.
#[derive(Clone)]
pub(crate) struct ReadCall {
    pub read: ChatRead,
    pub(super) sharing: Arc<ProjectSharing>,
    pub reply: mpsc::Sender<ChatOutcome>,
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
            ChatRead::Projects => return projects(&database, &self.sharing).map(Some),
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
            }
            | ChatRead::CommandDetails {
                project_id,
                thread_id,
                ..
            } => (project_id, Some(thread_id.as_str())),
        };
        let Some(project) = self.sharing.project(&database, project_id)? else {
            return Ok(None);
        };
        let grant = &project.grant;
        let Some(thread_id) = thread_id else {
            let ChatRead::Threads { offset, .. } = &self.read else {
                return Ok(None);
            };
            let mut list = threads(&database, project_id, grant, offset.unwrap_or_default())?;
            list["projectName"] = json!(project.name);
            return Ok(Some(list));
        };
        let Some(title) = thread_title(&database, project_id, grant, thread_id)? else {
            return Ok(None);
        };
        let target = json!({"sourceId":grant.source_id,"threadId":thread_id});
        let result = self.read_thread(context, &database, target, title)?;
        Ok(thread_title(&database, project_id, grant, thread_id)?.and(result))
    }

    /// Projects a thread read after the caller has established its local ownership.
    fn read_thread(
        &self,
        context: &Context,
        database: &Connection,
        mut target: Value,
        title: String,
    ) -> io::Result<Option<Value>> {
        let mut result = match &self.read {
            ChatRead::Open { .. } => {
                let page = native_chat_history::read_page(context, &target)?;
                let active = read_active_turn(context, &target)?;
                let mut opened = transcript::open(&page, &active);
                opened["title"] = json!(title);
                opened
            }
            ChatRead::Older { cursor, .. } => {
                target["cursor"] = json!(cursor);
                transcript::history(&native_chat_history::read_page(context, &target)?)
            }
            ChatRead::Follow { after, .. } => {
                target["after"] = json!(after);
                transcript::follow(&resume_live_thread(context, &target)?)
            }
            ChatRead::CommandDetails {
                turn_id, item_id, ..
            } => {
                if !self.sharing.share_command_details {
                    return Ok(None);
                }
                return command_details::read(context, database, &target, turn_id, item_id);
            }
            _ => return Ok(None),
        };
        result["commandDetailsShared"] = json!(self.sharing.share_command_details);
        Ok(Some(result))
    }
}

/// Reads the local catalogue for the approved project identities.
fn projects(database: &Connection, sharing: &ProjectSharing) -> io::Result<Value> {
    Ok(json!(
        sharing
            .projects(database)?
            .into_iter()
            .map(|project| json!({"id":project.id,"name":project.name}))
            .collect::<Vec<_>>()
    ))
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
         WHERE p.id=?1 AND p.source_id=?2 AND p.created_at=?3 AND p.kind='project' AND t.source_id=p.source_id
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
    database
        .query_row(
            "SELECT t.title FROM threads t JOIN projects p ON t.project_id=p.id
         WHERE t.id=?1 AND p.id=?2 AND p.source_id=?3 AND p.created_at=?4
           AND p.kind='project' AND t.source_id=p.source_id
           AND t.is_archived=0 AND t.parent_thread_id IS NULL AND t.sub_agent_source_json IS NULL",
            params![thread, project, grant.source_id, grant.created_at],
            |row| row.get(0),
        )
        .optional()
        .map_err(io::Error::other)
}
