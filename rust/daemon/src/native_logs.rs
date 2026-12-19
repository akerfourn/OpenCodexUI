mod policy;
mod storage;

use std::collections::{HashMap, VecDeque};
use std::io;

use rusqlite::Connection;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::application_wire::invalid;
use crate::cache_queue::CacheError;
pub(crate) use policy::Policies;
use policy::Policy;
use storage::Log;

const MAX_SESSION_BYTES: usize = 5 * 1024 * 1024;
const PAGE_DEFAULT: usize = 30;
const PAGE_LIMIT: usize = 200;

#[derive(Clone, Copy)]
pub(crate) enum Operation {
    List,
    Create,
    Delete,
    Clear,
    Maintain,
}

impl Operation {
    /// Selects the public log requests backed by the daemon.
    pub fn for_request(method: &str) -> Option<Self> {
        match method {
            "logs.list" => Some(Self::List),
            "logs.create" => Some(Self::Create),
            "logs.delete" => Some(Self::Delete),
            "logs.clear" => Some(Self::Clear),
            _ => None,
        }
    }
}

/// Owns the ordered log view and session retention for one native desktop connection.
pub(crate) struct Store {
    pub database_available: bool,
    policies: Policies,
    session: VecDeque<(Log, usize)>,
    session_bytes: usize,
    session_timestamp: i64,
    saved_timestamp: i64,
    clock: Option<Connection>,
}

impl Store {
    /// Starts with the profile's saved policies and an empty in-memory log.
    pub fn new(database_available: bool, policies: Policies) -> Self {
        Self {
            database_available,
            policies,
            session: VecDeque::new(),
            session_bytes: 0,
            session_timestamp: 0,
            saved_timestamp: 0,
            clock: None,
        }
    }

    /// Runs requests in order and returns committed events for the renderer.
    pub fn execute(
        &mut self,
        mut database: Option<&mut Connection>,
        operation: Operation,
        policies: Option<Policies>,
        request: &Value,
    ) -> Result<Value, CacheError> {
        let policies = policies.unwrap_or(self.policies);
        let mut events = Vec::new();
        let changed = self.update_policies(policies, &mut events);
        if (changed || matches!(operation, Operation::Maintain))
            && let Some(database) = database.as_deref_mut()
        {
            match storage::purge(database, policies) {
                Ok(true) => events.push(json!({"type":"logs.cleared"})),
                Ok(false) => {}
                Err(error) => eprintln!("Application log retention failed: {error}"),
            }
        }
        let reply = match operation {
            Operation::List => self.list(database.as_deref(), request)?,
            Operation::Create => self.create(database.as_deref(), request, &mut events)?,
            Operation::Delete => {
                let id = string_field(request, "logId")?;
                if let Some(database) = database {
                    database.execute("DELETE FROM logs WHERE id=?1", [id])?;
                }
                self.retain(|entry| entry.id != id);
                events.push(json!({"type":"logs.deleted","logId":id}));
                json!({"ok":true})
            }
            Operation::Clear => {
                self.clear(database.as_deref(), request)?;
                events.push(json!({"type":"logs.cleared"}));
                json!({"ok":true})
            }
            Operation::Maintain => Value::Null,
        };
        Ok(json!({"reply":reply,"events":events}))
    }

    /// Merges the persistent page with session records before deciding the next cursor.
    fn list(&self, database: Option<&Connection>, request: &Value) -> Result<Value, CacheError> {
        let limit = request["limit"]
            .as_f64()
            .filter(|limit| *limit > 0.0)
            .map(|limit| (limit as usize).clamp(1, PAGE_LIMIT))
            .unwrap_or(PAGE_DEFAULT);
        let before = request["beforeCreatedAt"].as_str();
        let before_id = request["beforeId"].as_str();
        let types = &request["types"];
        let mut logs = match database {
            Some(database) => storage::read(database, before, before_id, types, limit + 1)?,
            None => Vec::new(),
        };
        logs.extend(
            self.session
                .iter()
                .rev()
                .filter_map(|(log, _)| {
                    let within = before.is_none_or(|before| {
                        log.created_at.as_str() < before
                            || (log.created_at == before
                                && before_id.is_some_and(|id| log.id.as_str() < id))
                    });
                    let visible = types
                        .as_array()
                        .is_none_or(|types| types.iter().any(|kind| *kind == log.severity));
                    (within && visible).then_some(log)
                })
                .take(limit + 1)
                .cloned(),
        );
        logs.sort_unstable_by(|left, right| {
            (&right.created_at, &right.id).cmp(&(&left.created_at, &left.id))
        });
        let has_more = logs.len() > limit;
        logs.truncate(limit);
        Ok(json!({"logs":logs,"hasMore":has_more}))
    }

    /// Routes a log through its policy before exposing it as a committed event.
    fn create(
        &mut self,
        database: Option<&Connection>,
        request: &Value,
        events: &mut Vec<Value>,
    ) -> Result<Value, CacheError> {
        let severity = string_field(request, "logType")?;
        if !matches!(severity, "error" | "warning" | "info") {
            return Err(CacheError::Invalid("Invalid application log severity."));
        }
        let category = request["category"].as_str();
        if category.is_some_and(|category| category != "performanceSlowdown") {
            return Err(CacheError::Invalid("Invalid application log category."));
        }
        let policy = self.policies.select(severity, category);
        let is_session = matches!(policy, Policy::Session(_));
        if policy == Policy::Disabled || (!is_session && database.is_none()) {
            return Ok(json!({"ok":true}));
        }
        let message = string_field(request, "message")?;
        let timestamp = self.next_timestamp(is_session)?;
        let uuid = Uuid::new_v4();
        let log = Log {
            id: if is_session {
                format!("session-{uuid}")
            } else {
                uuid.to_string()
            },
            severity: severity.to_owned(),
            message: message.to_owned(),
            details: request["details"].clone(),
            created_at: timestamp,
            storage: if is_session { "session" } else { "persistent" },
            category: category.map(str::to_owned),
        };
        if let Policy::Session(limit) = policy {
            let bytes = serde_json::to_vec(&log).map_err(io::Error::other)?.len();
            if bytes > MAX_SESSION_BYTES {
                return Ok(json!({"ok":true}));
            }
            events.push(json!({"type":"logs.created","log":log}));
            self.trim_group(log.group(), limit - 1, events);
            self.session_bytes += bytes;
            self.session.push_back((log, bytes));
            while self.session_bytes > MAX_SESSION_BYTES {
                let (oldest, bytes) = self.session.pop_front().expect("nonempty session log");
                self.session_bytes -= bytes;
                events.push(deleted(&oldest.id));
            }
        } else if let Some(database) = database {
            storage::insert(database, &log)?;
            events.push(json!({"type":"logs.created","log":log}));
        }
        Ok(json!({"ok":true}))
    }

    /// Applies an explicit clear only after a successful SQLite write.
    fn clear(&mut self, database: Option<&Connection>, request: &Value) -> Result<(), CacheError> {
        let mode = string_field(request, "mode")?;
        if mode == "all" {
            if let Some(database) = database {
                database.execute("DELETE FROM logs", [])?;
            }
            self.retain(|_| false);
            return Ok(());
        }
        if mode != "olderThan" {
            return Err(CacheError::Invalid("Invalid application log clear mode."));
        }
        let unit = match request["unit"].as_str().unwrap_or("hours") {
            "hours" => "hours",
            "days" | "weeks" => "days",
            "months" => "months",
            _ => return Err(CacheError::Invalid("Invalid application log age unit.")),
        };
        let mut amount = request["amount"]
            .as_f64()
            .filter(|amount| *amount > 0.0)
            .map(f64::floor)
            .unwrap_or(24.0);
        if request["unit"] == "weeks" {
            amount *= 7.0;
        }
        let cutoff: String = self
            .clock()?
            .query_row(
                "SELECT strftime('%Y-%m-%dT%H:%M:%fZ','now','localtime',?1,'utc')",
                [format!("-{amount} {unit}")],
                |row| row.get::<_, Option<String>>(0),
            )?
            .ok_or_else(|| invalid("Invalid application log cutoff."))?;
        if let Some(database) = database {
            database.execute("DELETE FROM logs WHERE created_at < ?1", [&cutoff])?;
        }
        self.retain(|log| log.created_at >= cutoff);
        Ok(())
    }

    /// Removes session history only when its category is disabled or exceeds a session limit.
    fn update_policies(&mut self, policies: Policies, events: &mut Vec<Value>) -> bool {
        if self.policies == policies {
            return false;
        }
        self.policies = policies;
        let mut groups = HashMap::new();
        let mut disabled = Vec::new();
        for (index, (log, _)) in self.session.iter().enumerate() {
            match policies.select(&log.severity, log.category.as_deref()) {
                Policy::Disabled => disabled.push(index),
                Policy::Session(limit) => {
                    groups.entry(log.group().to_owned()).or_insert(limit);
                }
                _ => {}
            }
        }
        for index in disabled.into_iter().rev() {
            events.push(deleted(&self.remove_at(index).id));
        }
        for group in ["info", "performanceSlowdown"] {
            if let Some(limit) = groups.get(group) {
                self.trim_group(group, *limit, events);
            }
        }
        true
    }

    /// Evicts the oldest entries in one policy category.
    fn trim_group(&mut self, group: &str, limit: usize, events: &mut Vec<Value>) {
        let count = self
            .session
            .iter()
            .filter(|(log, _)| log.group() == group)
            .count();
        let mut remaining = count.saturating_sub(limit);
        self.session.retain(|(log, bytes)| {
            if remaining == 0 || log.group() != group {
                return true;
            }
            remaining -= 1;
            self.session_bytes -= bytes;
            events.push(deleted(&log.id));
            false
        });
    }

    /// Retains selected entries and updates the total byte budget.
    fn retain(&mut self, keep: impl Fn(&Log) -> bool) {
        self.session.retain(|(log, bytes)| {
            if keep(log) {
                return true;
            }
            self.session_bytes -= bytes;
            false
        });
    }

    /// Removes an entry at a previously observed index.
    fn remove_at(&mut self, index: usize) -> Log {
        let (log, bytes) = self.session.remove(index).expect("known session log index");
        self.session_bytes -= bytes;
        log
    }

    /// Uses SQLite's ISO UTC format even if the application has no persistent database.
    fn clock(&mut self) -> rusqlite::Result<&Connection> {
        if self.clock.is_none() {
            self.clock = Some(Connection::open_in_memory()?);
        }
        Ok(self.clock.as_ref().expect("initialized log clock"))
    }

    /// Preserves the legacy independent monotonic timestamp sequences for each storage type.
    fn next_timestamp(&mut self, session: bool) -> rusqlite::Result<String> {
        let clock = self.clock()?;
        let now: i64 = clock.query_row(
            "SELECT CAST(unixepoch('now','subsec') * 1000 AS INTEGER)",
            [],
            |row| row.get(0),
        )?;
        let cursor = if session {
            &mut self.session_timestamp
        } else {
            &mut self.saved_timestamp
        };
        *cursor = now.max(*cursor + 1);
        let millis = *cursor;
        self.clock()?.query_row(
            "SELECT strftime('%Y-%m-%dT%H:%M:%fZ',?1 / 1000.0,'unixepoch')",
            [millis],
            |row| row.get(0),
        )
    }
}

/// Reads a required string from the log request contract.
fn string_field<'a>(request: &'a Value, key: &str) -> Result<&'a str, CacheError> {
    request[key]
        .as_str()
        .ok_or_else(|| invalid(&format!("Missing application log field {key}.")).into())
}

/// Creates a renderer event for an explicit deletion or session eviction.
fn deleted(id: &str) -> Value {
    json!({"type":"logs.deleted","logId":id})
}
