use std::io;

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::application_wire::invalid;
use crate::native_chat_history::{self, PAGE_SIZE};
use crate::native_profile::{self, string};
use crate::native_runtime::Context;
use crate::{cache_profile, native_chat, native_workspace};

/// The actor authenticated by the private desktop connection to this profile.
const DESKTOP_ACTOR: &str = "local";
const RECOVERY_PAGES: usize = 3;

/// A client retry identity and the independent correlation sent to Codex.
pub(crate) struct TurnSend {
    request_id: String,
    fingerprint: String,
    message_id: String,
}

/// The result of resolving the durable receipt before issuing another send.
pub(crate) enum Retry {
    Send { thread_id: Option<String> },
    Return(Value),
}

struct Receipt {
    fingerprint: String,
    message_id: String,
    source_id: String,
    thread_id: Option<String>,
    expected_turn_id: Option<String>,
    state: String,
    turn_id: Option<String>,
}

impl TurnSend {
    /// Validates the optional UUID and binds it to the full request without storing the prompt.
    pub fn parse(request: &Value) -> io::Result<Option<Self>> {
        let Some(id) = request.get("clientRequestId") else {
            return Ok(None);
        };
        let id = id
            .as_str()
            .and_then(|id| Uuid::parse_str(id).ok())
            .ok_or_else(|| invalid("Expected a UUID for clientRequestId."))?;
        let mut payload = request.clone();
        if let Some(object) = payload.as_object_mut() {
            object.remove("clientRequestId");
        }
        payload.sort_all_objects();
        let mut digest = Sha256::new();
        serde_json::to_writer(&mut digest, &payload).map_err(io::Error::other)?;
        Ok(Some(Self {
            request_id: id.to_string(),
            fingerprint: format!("{:x}", digest.finalize()),
            message_id: Uuid::new_v4().to_string(),
        }))
    }

    /// Adds the daemon-owned message identity to an app-server call.
    pub fn correlate(&self, params: &mut Value) {
        params["clientUserMessageId"] = json!(self.message_id);
    }

    /// Freezes the destination in the same writer transaction as the execution guard.
    pub fn dispatch(
        &self,
        database: &Connection,
        source_id: &str,
        thread_id: Option<&str>,
        expected_turn_id: Option<&str>,
        reservation_id: Option<&str>,
    ) -> io::Result<()> {
        let state = if thread_id.is_some() {
            "sent"
        } else {
            "creating"
        };
        let inserted = database
            .execute(
                "INSERT INTO chat_send_receipts (
                    actor_id, request_id, fingerprint, message_id, source_id,
                    thread_id, expected_turn_id, reservation_id, state
                ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
                ON CONFLICT(actor_id, request_id) DO UPDATE SET
                    message_id = excluded.message_id, reservation_id = excluded.reservation_id,
                    state = 'sent'
                WHERE chat_send_receipts.state = 'ready'
                    AND chat_send_receipts.fingerprint = excluded.fingerprint
                    AND chat_send_receipts.source_id = excluded.source_id
                    AND chat_send_receipts.thread_id = excluded.thread_id",
                params![
                    DESKTOP_ACTOR,
                    self.request_id,
                    self.fingerprint,
                    self.message_id,
                    source_id,
                    thread_id,
                    expected_turn_id,
                    reservation_id,
                    state,
                ],
            )
            .map_err(io::Error::other)?;
        if inserted != 1 {
            return Err(invalid("This chat request already has a receipt."));
        }
        Ok(())
    }

    /// Binds an implicit creation atomically with the new cached conversation.
    pub fn created(&self, database: &Connection, thread_id: &str) -> io::Result<()> {
        Self::update(
            database,
            "UPDATE chat_send_receipts SET thread_id = ?2, state = 'ready'
             WHERE message_id = ?1 AND state = 'creating'",
            params![self.message_id, thread_id],
        )
    }

    /// Stores the positive Codex acknowledgement before replying to the client.
    pub fn accepted(&self, database: &Connection, turn_id: &str) -> io::Result<()> {
        Self::update(
            database,
            "UPDATE chat_send_receipts SET turn_id = ?2, state = 'accepted'
             WHERE message_id = ?1 AND (expected_turn_id IS NULL OR expected_turn_id = ?2)
                AND (state = 'sent' OR (state = 'accepted' AND turn_id = ?2))",
            params![self.message_id, turn_id],
        )
    }

    /// Records a definitive validation rejection while preserving the original request binding.
    pub fn rejected(&self, database: &Connection) -> io::Result<()> {
        Self::update(
            database,
            "UPDATE chat_send_receipts SET state = 'rejected'
             WHERE message_id = ? AND state IN ('creating', 'sent')",
            [&self.message_id],
        )
    }

    /// Applies a receipt transition only while it belongs to this dispatch.
    fn update(database: &Connection, sql: &str, params: impl rusqlite::Params) -> io::Result<()> {
        let rows = database.execute(sql, params).map_err(io::Error::other)?;
        if rows != 1 {
            return Err(invalid(
                "The chat send receipt changed before confirmation.",
            ));
        }
        Ok(())
    }

    /// Replays a known outcome or checks Codex for positive evidence before reporting uncertainty.
    pub fn resolve(&self, context: &Context, check_history: bool) -> io::Result<Retry> {
        let database = cache_profile::read(&context.cache).map_err(io::Error::other)?;
        let Some(receipt) = self.read(&database)? else {
            return Ok(Retry::Send { thread_id: None });
        };
        if receipt.state == "ready" {
            return Ok(Retry::Send {
                thread_id: receipt.thread_id,
            });
        }
        if receipt.state == "rejected" {
            return Err(invalid("Codex rejected this chat send."));
        }
        if let Some(result) = receipt.result() {
            return Ok(Retry::Return(result));
        }
        if check_history && receipt.state == "sent" {
            if let Err(error) = receipt.recover(context) {
                eprintln!("Unable to confirm a chat send from Codex history: {error}");
            }
            if let Some(result) = self.read(&database)?.and_then(|current| current.result()) {
                return Ok(Retry::Return(result));
            }
        }
        Ok(Retry::Return(
            json!({"status":"unconfirmed","threadId":receipt.thread_id}),
        ))
    }

    /// Refuses reuse of a UUID with a different message, destination or operation.
    fn read(&self, database: &Connection) -> io::Result<Option<Receipt>> {
        let receipt = database
            .query_row(
                "SELECT fingerprint, message_id, source_id, thread_id, expected_turn_id, state, turn_id
                 FROM chat_send_receipts WHERE actor_id = ? AND request_id = ?",
                params![DESKTOP_ACTOR, self.request_id],
                |row| {
                    Ok(Receipt {
                        fingerprint: row.get(0)?,
                        message_id: row.get(1)?,
                        source_id: row.get(2)?,
                        thread_id: row.get(3)?,
                        expected_turn_id: row.get(4)?,
                        state: row.get(5)?,
                        turn_id: row.get(6)?,
                    })
                },
            )
            .optional()
            .map_err(io::Error::other)?;
        if receipt
            .as_ref()
            .is_some_and(|receipt| receipt.fingerprint != self.fingerprint)
        {
            return Err(invalid(
                "The clientRequestId is already bound to a different chat request.",
            ));
        }
        Ok(receipt)
    }
}

impl Receipt {
    /// Restores the same wire result as the original successful send.
    fn result(&self) -> Option<Value> {
        Some(json!({"threadId":self.thread_id.as_ref()?,"turnId":self.turn_id.as_ref()?}))
    }

    /// Searches recent source history after a lost reply or daemon restart.
    fn recover(&self, context: &Context) -> io::Result<()> {
        let Some(thread) = self.thread_id.as_deref() else {
            return Ok(());
        };
        let database = cache_profile::read(&context.cache).map_err(io::Error::other)?;
        let stored = native_profile::thread(&database, thread)?;
        if stored
            .as_ref()
            .and_then(|stored| string(&stored["sourceId"]))
            != Some(&self.source_id)
        {
            return Ok(());
        }
        let source = context.connect(Some(&self.source_id), false, false, false)?;
        let reply = native_chat::read_thread(&source, thread)?;
        let metadata = &reply["thread"];
        native_chat_history::verify_id(metadata, thread)?;
        let mut page = native_chat_history::latest(&source, thread, metadata)?;
        for index in 0..RECOVERY_PAGES {
            if let Some(turn) = page.turns.iter().find(|turn| self.matches(turn)) {
                let mut database = native_profile::write_connection(&context.cache)?;
                let transaction = database
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(io::Error::other)?;
                source.verify_current(&transaction)?;
                observe_turn(&transaction, &self.source_id, thread, turn)
                    .map_err(io::Error::other)?;
                transaction.commit().map_err(io::Error::other)?;
                break;
            }
            let Some(cursor) = page.cursor.as_deref() else {
                break;
            };
            if index + 1 == RECOVERY_PAGES {
                break;
            }
            page = native_chat_history::live_page(&source, thread, Some(cursor), PAGE_SIZE)?;
        }
        Ok(())
    }

    /// Recognizes the exact sent message even if several steers have identical text.
    fn matches(&self, turn: &Value) -> bool {
        let Some(id) = string(&turn["id"]) else {
            return false;
        };
        self.expected_turn_id
            .as_deref()
            .is_none_or(|expected| id == expected)
            && turn["items"].as_array().is_some_and(|items| {
                items
                    .iter()
                    .any(|item| message_id(item) == Some(&self.message_id))
            })
    }
}

/// Keeps only a user-message correlation supplied by Codex.
fn message_id(item: &Value) -> Option<&str> {
    if item["type"] != "userMessage" {
        return None;
    }
    let id = string(&item["clientId"])?;
    Uuid::parse_str(id).ok()?;
    Some(id)
}

/// Extracts a durable send observation without copying the user message into the queue.
pub(crate) fn item_observation(source: &str, frame: &Value) -> Option<Value> {
    if frame["method"] != "opencodex/chat/event"
        || !matches!(
            frame["params"]["kind"].as_str(),
            Some("item.started" | "item.completed")
        )
    {
        return None;
    }
    let payload = &frame["params"]["payload"];
    Some(json!({
        "messageId": message_id(&payload["item"])?,
        "sourceId": source,
        "threadId": string(&payload["threadId"])?,
        "turnId": string(&payload["turnId"])?,
    }))
}

/// Confirms a correlated live observation and adopts its existing workspace reservation.
pub(crate) fn observe_item(database: &mut Connection, evidence: &Value) -> rusqlite::Result<()> {
    let transaction = database.transaction_with_behavior(TransactionBehavior::Immediate)?;
    accept_observation(
        &transaction,
        evidence["messageId"].as_str().unwrap_or_default(),
        evidence["sourceId"].as_str().unwrap_or_default(),
        evidence["threadId"].as_str().unwrap_or_default(),
        evidence["turnId"].as_str().unwrap_or_default(),
        false,
    )?;
    transaction.commit()
}

/// Accepts matching user input in a complete turn event or a hydrated history page.
pub(crate) fn observe_turn(
    database: &Connection,
    source: &str,
    thread: &str,
    raw_turn: &Value,
) -> rusqlite::Result<()> {
    let (Some(turn), Some(items)) = (string(&raw_turn["id"]), raw_turn["items"].as_array()) else {
        return Ok(());
    };
    let terminal = matches!(
        raw_turn["status"].as_str(),
        Some("completed" | "interrupted" | "failed")
    );
    for id in items.iter().filter_map(message_id) {
        accept_observation(database, id, source, thread, turn, terminal)?;
    }
    Ok(())
}

/// Confirms only the matching destination and, for steers, the expected turn.
fn accept_observation(
    database: &Connection,
    message_id: &str,
    source: &str,
    thread: &str,
    turn: &str,
    terminal: bool,
) -> rusqlite::Result<()> {
    let reservation: Option<String> = database
        .query_row(
            "UPDATE chat_send_receipts SET state = 'accepted', turn_id = ?4
             WHERE message_id = ?1 AND source_id = ?2 AND thread_id = ?3 AND state = 'sent'
                AND (expected_turn_id IS NULL OR expected_turn_id = ?4)
             RETURNING reservation_id",
            params![message_id, source, thread, turn],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten();
    if let Some(reservation) = reservation {
        native_workspace::acknowledge_turn(database, &reservation, turn, terminal)?;
    }
    Ok(())
}
