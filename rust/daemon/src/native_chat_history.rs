use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::sync::{Arc, Mutex};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::{Value, json};

use crate::application_wire::invalid;
use crate::native_chat::{merge_display, read_thread, thread_source};
use crate::native_chat_mapping as mapping;
use crate::native_profile::{self, string};
use crate::native_runtime::{Connected, Context, required};
use crate::{native_workspace, native_workspace_switch};

mod reader;
mod source;

pub(crate) use reader::read_page;
use source::legacy_turns;
pub(crate) use source::{find_turn, latest, live_page, turn_id, verify_id};

pub(crate) const PAGE_SIZE: usize = 20;

/// Keeps desktop history windows and independent reader cursors within this connection.
#[derive(Default)]
pub(crate) struct Histories {
    windows: Mutex<BTreeMap<String, Arc<Mutex<Window>>>>,
    cursors: reader::Cursors,
}

#[derive(Default)]
pub(crate) struct Window {
    source: Option<String>,
    older: Option<Earlier>,
    oldest: Option<String>,
    seen_turns: BTreeSet<String>,
    seen_cursors: BTreeSet<String>,
}

#[derive(Clone, Eq, PartialEq)]
enum Earlier {
    Cached(String),
    Legacy(String),
    Paged(String),
}

pub(crate) struct Page {
    pub turns: Vec<Value>,
    pub cursor: Option<String>,
    pub paginated: bool,
}

type Revision = Option<(Option<String>, Option<String>)>;

impl Histories {
    /// Serializes a thread's reads and rollback publication without holding a global lock during RPC.
    pub fn window(&self, id: &str) -> Arc<Mutex<Window>> {
        self.windows
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entry(id.into())
            .or_default()
            .clone()
    }
}

/// Opens the bounded latest page, falling back to the existing SQLite history when offline.
pub(crate) fn open(context: &Context, request: &Value, recover: bool) -> io::Result<Value> {
    let id = required(request, "threadId")?;
    let mut db = native_profile::write_connection(&context.cache)?;
    let stored = native_profile::thread(&db, id)?;
    let source = thread_source(stored.as_ref(), string(&request["sourceId"]))?;
    if request["type"] == "threads.readReadonly" {
        return read_readonly(context, &mut db, id, source);
    }
    let window = context.histories.window(id);
    let mut window = window
        .try_lock()
        .map_err(|_| invalid("This conversation's history is already being refreshed."))?;
    if recover {
        context.emit(json!({"type":"thread.recovery.started","sourceId":source,"threadId":id}))?;
    }
    let result = read_latest(context, &mut db, id, source, stored.as_ref(), recover);
    let (thread, raw, older) = match result {
        Ok(page) => page,
        Err(error) => {
            if recover {
                context.emit(
                    json!({"type":"thread.recovery.completed","sourceId":source,"threadId":id}),
                )?;
            }
            return Err(error);
        }
    };
    let has_more = older.is_some();
    window.reset(source, &raw, older);
    let turns = mapping::turns(&db, id, &raw);
    if !thread.is_null() {
        context.emit(json!({"type":"thread.opened","thread":thread,"turns":turns,"hasMoreOlderMessages":has_more}))?;
    }
    if recover {
        context
            .emit(json!({"type":"thread.recovery.completed","sourceId":source,"threadId":id}))?;
        return Ok(json!({"ok":true}));
    }
    Ok(json!({"thread":thread,"turns":turns}))
}

/// Keeps the full cached snapshot available to secondary views without a scrolling cursor.
fn read_readonly(
    context: &Context,
    db: &mut Connection,
    id: &str,
    source: Option<&str>,
) -> io::Result<Value> {
    let tx = db.transaction().map_err(io::Error::other)?;
    let stored = native_profile::thread(&tx, id)?;
    let source = thread_source(stored.as_ref(), source)?;
    if let Some(thread) = &stored {
        let (raw, _) = native_profile::turn_window(&tx, id, None, None)?;
        if !raw.is_empty() || source.is_none() {
            return Ok(json!({"thread":thread,"turns":mapping::turns(&tx, id, &raw)}));
        }
    }
    tx.commit().map_err(io::Error::other)?;
    let source = source.ok_or_else(|| invalid("The conversation is unavailable."))?;
    let (thread, raw, _) = live_latest(context, db, id, source, stored.as_ref(), true)?;
    Ok(json!({"thread":thread,"turns":mapping::turns(db, id, &raw)}))
}

/// Loads the previous page from that window's explicit source or cache anchor.
pub(crate) fn load_older(context: &Context, request: &Value) -> io::Result<Value> {
    let id = required(request, "threadId")?;
    let window = context.histories.window(id);
    let mut window = window
        .try_lock()
        .map_err(|_| invalid("This conversation's history is already being refreshed."))?;
    let Some(older) = window.older.clone() else {
        return Ok(older_result(Vec::new(), false));
    };
    let mut db = native_profile::write_connection(&context.cache)?;
    if let Some(stored) = native_profile::thread(&db, id)?
        && string(&stored["sourceId"]) != window.source.as_deref()
    {
        return Err(invalid(
            "The conversation's source changed. Reopen its history.",
        ));
    }
    let (raw, next) = older_page(
        context,
        &mut db,
        id,
        window.source.as_deref(),
        older,
        window.oldest.as_deref(),
    )?;
    if let Some(Earlier::Paged(cursor)) = &next
        && !window.seen_cursors.insert(cursor.clone())
    {
        return Err(invalid("Codex repeated a conversation history cursor."));
    }
    if let Some(first) = raw.first().and_then(turn_id) {
        window.oldest = Some(first.into());
    }
    let added: Vec<_> = raw
        .into_iter()
        .filter(|turn| turn_id(turn).is_some_and(|id| window.seen_turns.insert(id.into())))
        .collect();
    window.older = next;
    let has_more = window.older.is_some();
    let turns = mapping::turns(&db, id, &added);
    if !turns.is_empty() {
        context.emit(
            json!({"type":"thread.turns.prepended","threadId":id,"sourceId":window.source,
            "turns":turns,"hasMoreOlderMessages":has_more}),
        )?;
    }
    Ok(older_result(turns, has_more))
}

impl Window {
    /// Publishes an already committed history edit using the same view as a normal open.
    pub fn publish(
        context: &Context,
        db: &Connection,
        window: &mut Self,
        id: &str,
        source: &str,
        page: &Page,
    ) -> io::Result<()> {
        let thread = native_profile::thread(db, id)?
            .ok_or_else(|| invalid("The edited conversation is unavailable."))?;
        let raw = native_profile::page_turns(db, id, page.visible())?;
        let older = page.earlier();
        let has_more = older.is_some();
        window.reset(Some(source), &raw, older);
        let turns = mapping::turns(db, id, &raw);
        context.emit(json!({"type":"thread.opened","thread":thread,"turns":turns,
            "hasMoreOlderMessages":has_more,"historyReplaced":true}))
    }

    /// Reanchors the view after an open, recovery or confirmed edit.
    fn reset(&mut self, source: Option<&str>, turns: &[Value], older: Option<Earlier>) {
        self.source = source.map(str::to_owned);
        self.oldest = turns.first().and_then(turn_id).map(str::to_owned);
        self.seen_turns = turns
            .iter()
            .filter_map(turn_id)
            .map(str::to_owned)
            .collect();
        self.seen_cursors.clear();
        if let Some(Earlier::Paged(cursor)) = &older {
            self.seen_cursors.insert(cursor.clone());
        }
        self.older = older;
    }
}

/// Resolves any persisted execution before refetching live history during explicit recovery.
fn read_latest(
    context: &Context,
    db: &mut Connection,
    id: &str,
    source: Option<&str>,
    stored: Option<&Value>,
    recover: bool,
) -> io::Result<(Value, Vec<Value>, Option<Earlier>)> {
    if recover {
        let source = source.ok_or_else(|| invalid("The conversation has no source to recover."))?;
        native_workspace_switch::reconcile_thread(context, db, id)?;
        let stored = native_profile::thread(db, id)?;
        if stored.is_none() {
            return Ok((Value::Null, Vec::new(), None));
        }
        return live_latest(context, db, id, source, stored.as_ref(), false);
    }
    if let Some(source) = source {
        match live_latest(context, db, id, source, stored, false) {
            Ok(page) => return Ok(page),
            Err(error) if stored.is_none() => return Err(error),
            Err(_) => {}
        }
    }
    let thread = native_profile::thread(db, id)?
        .ok_or_else(|| invalid("The conversation is unavailable."))?;
    let (raw, earlier) = cached(db, id, None)?;
    Ok((thread, raw, earlier))
}

/// Opens one source-owned conversation while keeping its persisted display overrides.
fn live_latest(
    context: &Context,
    db: &mut Connection,
    id: &str,
    source: &str,
    stored: Option<&Value>,
    readonly: bool,
) -> io::Result<(Value, Vec<Value>, Option<Earlier>)> {
    let revision = revision(db, id)?;
    let client = context.connect(Some(source), false, false, false)?;
    let raw = read_thread(&client, id)?;
    let metadata = &raw["thread"];
    verify_id(metadata, id)?;
    let page = latest(&client, id, metadata)?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(io::Error::other)?;
    client.verify_current(&tx)?;
    validate_revision(&tx, id, source, revision)?;
    let still_owned = native_profile::thread(&tx, id)?;
    if stored.is_some() && still_owned.is_none() {
        return Err(invalid(
            "The conversation was removed while loading history.",
        ));
    }
    thread_source(still_owned.as_ref(), Some(source))?;
    let mut thread = mapping::thread(
        &tx,
        metadata,
        source,
        &Value::Null,
        &Value::Null,
        still_owned
            .as_ref()
            .is_some_and(|thread| thread["isArchived"] == true),
        false,
    );
    if let Some(stored) = &still_owned {
        merge_display(&mut thread, stored);
    }
    if string(&thread["parentThreadId"]).is_some() {
        if !crate::native_thread_hierarchy::store(&tx, &mut thread, source)? {
            return Err(invalid("The sub-agent's persisted hierarchy changed."));
        }
    } else if let Some(path) = string(&metadata["cwd"])
        && thread["projectPath"] == path
        && let Ok(workspace) =
            native_workspace::index_workspace(&tx, source, path, still_owned.as_ref().map(|_| id))
    {
        native_profile::write_thread(&tx, &workspace, &thread)?;
    }
    if native_profile::thread(&tx, id)?.is_some() {
        native_profile::upsert_turns(&tx, id, source, &page.turns)?;
        write_latest(&tx, id, source, &page)?;
    }
    let earlier = page.earlier();
    let visible = if readonly {
        &page.turns
    } else {
        page.visible()
    };
    let raw = native_profile::page_turns(&tx, id, visible)?;
    tx.commit().map_err(io::Error::other)?;
    Ok((thread, raw, earlier))
}

impl Page {
    /// Caps the initial renderer payload while preserving the original turn ordering.
    pub fn visible(&self) -> &[Value] {
        &self.turns[self.turns.len().saturating_sub(PAGE_SIZE)..]
    }

    /// Uses an opaque Codex cursor where available and a verified legacy anchor otherwise.
    fn earlier(&self) -> Option<Earlier> {
        if let Some(cursor) = &self.cursor {
            return Some(Earlier::Paged(cursor.clone()));
        }
        if self.turns.len() > PAGE_SIZE {
            return self
                .visible()
                .first()
                .and_then(turn_id)
                .map(|id| Earlier::Legacy(id.into()));
        }
        None
    }
}

/// Resolves one earlier page and falls back only to a known cache anchor if a source is unavailable.
fn older_page(
    context: &Context,
    db: &mut Connection,
    id: &str,
    source: Option<&str>,
    earlier: Earlier,
    oldest: Option<&str>,
) -> io::Result<(Vec<Value>, Option<Earlier>)> {
    if let Earlier::Cached(before) = earlier {
        return cached(db, id, Some(&before));
    }
    let source = source.ok_or_else(|| invalid("The history source is unavailable."))?;
    let client = match context.connect(Some(source), false, false, false) {
        Ok(client) => client,
        Err(error) => {
            let Some(before) = oldest else {
                return Err(error);
            };
            let result = cached(db, id, Some(before))?;
            return if result.0.is_empty() {
                Err(error)
            } else {
                Ok(result)
            };
        }
    };
    let revision = revision(db, id)?;
    match earlier {
        Earlier::Paged(cursor) => {
            let page = live_page(&client, id, Some(&cursor), PAGE_SIZE)?;
            if revision.is_some() {
                persist_older(db, id, &client, &page, revision, oldest)?;
            }
            let next = page.cursor.map(Earlier::Paged);
            Ok((native_profile::page_turns(db, id, &page.turns)?, next))
        }
        Earlier::Legacy(before) => {
            let mut turns = legacy_turns(&client, id)?;
            let offset = turns
                .iter()
                .position(|turn| turn_id(turn) == Some(&before))
                .ok_or_else(|| {
                    invalid(
                        "The conversation history changed. Reopen it before loading older turns.",
                    )
                })?;
            turns.truncate(offset);
            let raw = &turns[turns.len().saturating_sub(PAGE_SIZE)..];
            let next = (turns.len() > PAGE_SIZE)
                .then(|| {
                    raw.first()
                        .and_then(turn_id)
                        .map(|id| Earlier::Legacy(id.into()))
                })
                .flatten();
            if revision.is_some() {
                let page = Page {
                    turns: raw.to_vec(),
                    cursor: None,
                    paginated: false,
                };
                persist_older(db, id, &client, &page, revision, Some(&before))?;
            }
            Ok((native_profile::page_turns(db, id, raw)?, next))
        }
        Earlier::Cached(_) => unreachable!(),
    }
}

/// Reads one cached window using an anchor that remains local to this desktop connection.
fn cached(
    db: &Connection,
    id: &str,
    before: Option<&str>,
) -> io::Result<(Vec<Value>, Option<Earlier>)> {
    let (turns, more) = native_profile::turn_window(db, id, before, Some(PAGE_SIZE))?;
    let next = more
        .then(|| {
            turns
                .first()
                .and_then(turn_id)
                .map(|id| Earlier::Cached(id.into()))
        })
        .flatten();
    Ok((turns, next))
}

/// Captures a shared cache revision so an old engine reply cannot resurrect rolled-back turns.
fn revision(db: &Connection, id: &str) -> io::Result<Revision> {
    db.query_row(
        "SELECT newest_turn_id,last_synced_at FROM threads WHERE id=?",
        [id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .optional()
    .map_err(io::Error::other)
}

/// Adds older turns without rewriting sync metadata for the latest observed page.
fn persist_older(
    db: &mut Connection,
    id: &str,
    client: &Connected<'_>,
    page: &Page,
    expected: Revision,
    older_than: Option<&str>,
) -> io::Result<()> {
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(io::Error::other)?;
    client.verify_current(&tx)?;
    let source = &client.source_id;
    validate_revision(&tx, id, source, expected)?;
    native_profile::upsert_turns(&tx, id, source, &page.turns)?;
    if let Some(anchor) = older_than
        && page.paginated
    {
        tx.execute(
            "UPDATE threads SET older_cursor=?1,oldest_turn_id=COALESCE(?2,oldest_turn_id),
            has_loaded_all_older_turns=?3 WHERE id=?4 AND source_id=?5 AND oldest_turn_id=?6",
            params![
                page.cursor,
                page.turns.first().and_then(turn_id),
                page.cursor.is_none(),
                id,
                source,
                anchor
            ],
        )
        .map_err(io::Error::other)?;
    }
    tx.commit().map_err(io::Error::other)
}

/// Prevents a history response received before an execution or deletion from restoring stale data.
fn validate_revision(
    db: &Connection,
    id: &str,
    source: &str,
    expected: Revision,
) -> io::Result<()> {
    let current = revision(db, id)?;
    let mutation: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM workspace_execution_reservations
        WHERE source_id=? AND thread_id=? AND operation IN ('delete','rollback'))",
            params![source, id],
            |row| row.get(0),
        )
        .map_err(io::Error::other)?;
    if mutation || current != expected {
        return Err(invalid(
            "The conversation history changed while it was being read.",
        ));
    }
    Ok(())
}

/// Publishes sync fields understood by the Node cache reader and used by later desktop opens.
pub(crate) fn write_latest(db: &Connection, id: &str, source: &str, page: &Page) -> io::Result<()> {
    db.execute("UPDATE threads SET newest_turn_id=?1,oldest_turn_id=?2,older_cursor=?3,has_loaded_latest=1,
        has_loaded_all_older_turns=?4,last_synced_at=strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id=?5 AND source_id=?6",
        params![page.turns.last().and_then(turn_id),page.turns.first().and_then(turn_id),page.cursor,
        page.cursor.is_none(),id,source]).map_err(io::Error::other)?;
    Ok(())
}

/// Keeps the existing renderer pagination result shape.
fn older_result(turns: Vec<Value>, more: bool) -> Value {
    json!({"turns":turns,"hasMoreOlderMessages":more})
}
