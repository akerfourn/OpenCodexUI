use std::collections::BTreeSet;
use std::fmt::Write;
use std::io;

use rusqlite::{Connection, params};
use serde_json::{Value, json};

use crate::native_profile::string;

/// Stores the legacy structural spawn event when an explicit spawn has not already identified the child.
pub(super) fn record(
    db: &Connection,
    source: &str,
    id: &str,
    thread: &Value,
) -> io::Result<Option<Value>> {
    let parent = thread["parentThreadId"]
        .as_str()
        .expect("stored descendant has a parent");
    let path = string(&thread["subAgentSource"]["agentPath"]);
    let concrete = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM collaboration_events e
         WHERE e.source_id=?1 AND e.action='spawn'
           AND NOT EXISTS(SELECT 1 FROM json_each(e.evidence_json) WHERE value='structuralInference')
           AND (EXISTS(SELECT 1 FROM json_each(e.receiver_thread_ids_json) WHERE value=?2)
             OR (e.sender_thread_id=?3 AND ?4 IS NOT NULL AND
                 EXISTS(SELECT 1 FROM json_each(e.receiver_agent_paths_json) WHERE value=?4))))",
        params![source, id, parent, path], |row| row.get::<_, bool>(0),
    ).map_err(io::Error::other)?;
    if concrete {
        return Ok(None);
    }
    let event_id = format!(
        "collaboration:{}:{}:-:structural%3A{}",
        encode(source),
        encode(parent),
        encode(id)
    );
    let receivers = json!([id]);
    let paths = json!(path.into_iter().collect::<Vec<_>>());
    let mut statuses = json!({});
    if let Some(status) = string(&thread["status"]) {
        statuses[id] = json!(status);
    }
    let role =
        string(&thread["agentRole"]).or_else(|| string(&thread["subAgentSource"]["agentRole"]));
    let evidence = json!(["structuralInference"]);
    db.execute("INSERT INTO collaboration_events (id,source_id,thread_id,action,sender_thread_id,
        receiver_thread_ids_json,receiver_agent_paths_json,model,reasoning_effort,agent_role,status,
        target_agent_statuses_json,evidence_json,first_observed_at,updated_at)
      VALUES (?1,?2,?3,'spawn',?3,?4,?5,?6,?7,?8,'completed',?9,?10,
        strftime('%Y-%m-%dT%H:%M:%fZ','now'),strftime('%Y-%m-%dT%H:%M:%fZ','now'))
      ON CONFLICT(source_id,id) DO UPDATE SET
         target_agent_statuses_json=excluded.target_agent_statuses_json,
         receiver_agent_paths_json=excluded.receiver_agent_paths_json,
         agent_role=COALESCE(excluded.agent_role,collaboration_events.agent_role),updated_at=excluded.updated_at",
        params![event_id, source, parent, receivers.to_string(), paths.to_string(), string(&thread["model"]),
            string(&thread["reasoningEffort"]), role, statuses.to_string(), evidence.to_string()],
    ).map_err(io::Error::other)?;
    Ok(Some(
        json!({"id":event_id,"sourceId":source,"threadId":parent,"turnId":null,"callId":null,
        "action":"spawn","toolName":null,"senderThreadId":parent,"senderAgentPath":null,
        "receiverThreadIds":receivers,"receiverAgentPaths":paths,"prompt":null,"result":null,
        "taskName":null,"model":thread["model"],"reasoningEffort":thread["reasoningEffort"],"agentRole":role,
        "forkTurns":null,"status":"completed","targetAgentStatuses":statuses,"evidence":evidence}),
    ))
}

/// Hides structural records superseded by concrete events within the requested tree.
pub(crate) fn suppress(mut events: Value) -> Value {
    let Some(rows) = events.as_array_mut() else {
        return events;
    };
    let mut ids = BTreeSet::new();
    let mut paths = BTreeSet::new();
    for event in rows
        .iter()
        .filter(|event| event["action"] == "spawn" && !structural(event))
    {
        ids.extend(strings(&event["receiverThreadIds"]).map(str::to_owned));
        paths.extend(strings(&event["receiverAgentPaths"]).map(str::to_owned));
    }
    rows.retain(|event| {
        !structural(event)
            || (!strings(&event["receiverThreadIds"]).any(|id| ids.contains(id))
                && !strings(&event["receiverAgentPaths"]).any(|path| paths.contains(path)))
    });
    events
}

/// Reads the provenance marker written by either backend.
fn structural(event: &Value) -> bool {
    strings(&event["evidence"]).any(|evidence| evidence == "structuralInference")
}

/// Extracts string labels from stored protocol arrays.
fn strings(value: &Value) -> impl Iterator<Item = &str> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
}

/// Matches the existing JavaScript ID encoding so switching backends cannot duplicate a spawn.
fn encode(value: &str) -> String {
    let mut encoded = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            encoded.push(char::from(byte));
        } else {
            let _ = write!(encoded, "%{byte:02X}");
        }
    }
    encoded
}
