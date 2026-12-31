use std::collections::VecDeque;

use serde_json::{Value, json};
use uuid::Uuid;

const MAX_STREAMS: usize = 128;
const MAX_EVENTS: usize = 128;
const MAX_BYTES: usize = 256 * 1024;

/// Keeps a bounded replay window for each recently read or updated conversation.
#[derive(Default)]
pub(crate) struct ThreadStreams {
    streams: VecDeque<Stream>,
}

struct Stream {
    source: String,
    thread: String,
    id: String,
    revision: u64,
    events: VecDeque<(usize, Value)>,
    bytes: usize,
    last_completion: Option<Value>,
}

impl ThreadStreams {
    /// Appends one visible change to the conversation's ordered stream.
    pub fn record(&mut self, source: &str, thread: &str, change: Value) -> Value {
        let stream = self.access(source, thread);
        stream.revision += 1;
        if change["kind"] == "completed" {
            let turn = &change["turn"];
            stream.last_completion = Some(json!({
                "id":turn["id"],"threadId":turn["threadId"],"status":turn["status"],
                "startedAt":turn["startedAt"],"completedAt":turn["completedAt"],
                "durationMs":turn["durationMs"],"errorMessage":turn["errorMessage"],"items":[]
            }));
        }
        let event = json!({"type":"thread.live.updated","sourceId":source,"threadId":thread,
            "position":stream.position(),"change":change});
        let bytes = event.to_string().len();
        stream.events.push_back((bytes, event.clone()));
        stream.bytes += bytes;
        while stream.events.len() > MAX_EVENTS || stream.bytes > MAX_BYTES {
            if let Some((bytes, _)) = stream.events.pop_front() {
                stream.bytes -= bytes;
            }
        }
        event
    }

    /// Pins an active snapshot to the same revision as the replay log.
    pub fn snapshot(&mut self, source: &str, thread: &str, snapshot: &mut Value) {
        let stream = self.access(source, thread);
        snapshot["position"] = stream.position();
        if let Some(completed) = &stream.last_completion {
            let retained = stream
                .events
                .iter()
                .rev()
                .find(|(_, event)| event["change"]["kind"] == "completed")
                .map(|(_, event)| &event["change"]["turn"]);
            snapshot["recentCompletedTurn"] = retained.unwrap_or(completed).clone();
        }
    }

    /// Returns only a contiguous suffix from the requested source and session.
    pub fn replay(&mut self, source: &str, thread: &str, after: &Value) -> Option<Value> {
        let stream = self.access(source, thread);
        let revision = after["revision"].as_u64()?;
        if after["streamId"] != stream.id || revision > stream.revision {
            return None;
        }
        let count = usize::try_from(stream.revision - revision).ok()?;
        if count > stream.events.len() {
            return None;
        }
        let events: Vec<_> = stream
            .events
            .iter()
            .skip(stream.events.len() - count)
            .map(|(_, event)| event)
            .collect();
        Some(json!({"kind":"replay","events":events}))
    }

    /// Invalidates positions from a retired Codex source connection.
    pub fn retire(&mut self, source: &str) {
        self.streams.retain(|stream| stream.source != source);
    }

    /// Expires positions whose historical base was replaced or deleted.
    pub fn invalidate(&mut self, source: &str, thread: &str) {
        self.streams
            .retain(|stream| stream.source != source || stream.thread != thread);
    }

    /// Keeps the latest accessed conversations when the replay cache fills.
    fn access(&mut self, source: &str, thread: &str) -> &mut Stream {
        let existing = self
            .streams
            .iter()
            .position(|stream| stream.source == source && stream.thread == thread);
        let stream = existing.and_then(|index| self.streams.remove(index));
        if self.streams.len() == MAX_STREAMS {
            self.streams.pop_front();
        }
        self.streams.push_back(stream.unwrap_or_else(|| Stream {
            source: source.into(),
            thread: thread.into(),
            id: Uuid::new_v4().to_string(),
            revision: 0,
            bytes: 0,
            events: VecDeque::new(),
            last_completion: None,
        }));
        self.streams
            .back_mut()
            .expect("accessed stream is retained")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_replay_should_require_a_new_snapshot_when_the_cursor_falls_out_of_the_window() {
        let mut streams = ThreadStreams::default();
        let mut snapshot = json!({});
        streams.snapshot("source", "thread", &mut snapshot);
        let initial = snapshot["position"].clone();

        for _ in 0..MAX_EVENTS {
            streams.record("source", "thread", json!({"kind":"closed"}));
        }
        let replay = streams.replay("source", "thread", &initial).unwrap();
        assert_eq!(replay["events"].as_array().unwrap().len(), MAX_EVENTS);

        streams.record("source", "thread", json!({"kind":"closed"}));
        assert!(streams.replay("source", "thread", &initial).is_none());
    }

    #[test]
    fn test_replay_should_reject_a_position_after_a_history_edit() {
        let mut streams = ThreadStreams::default();
        let completed = streams.record(
            "source",
            "thread",
            json!({"kind":"completed","turn":{"id":"last"}}),
        );

        streams.invalidate("source", "thread");
        let mut snapshot = json!({});
        streams.snapshot("source", "thread", &mut snapshot);

        assert!(
            streams
                .replay("source", "thread", &completed["position"])
                .is_none()
        );
        assert!(snapshot.get("recentCompletedTurn").is_none());
    }

    #[test]
    fn test_snapshot_should_retain_completion_when_its_payload_exceeds_the_replay_budget() {
        let mut streams = ThreadStreams::default();
        let mut initial = json!({});
        streams.snapshot("source", "thread", &mut initial);
        streams.record("source", "thread", json!({
            "kind":"completed",
            "turn":{"id":"last","status":"completed","items":[{"content":"x".repeat(MAX_BYTES)}]}
        }));

        assert!(
            streams
                .replay("source", "thread", &initial["position"])
                .is_none()
        );
        let mut snapshot = json!({});
        streams.snapshot("source", "thread", &mut snapshot);
        assert_eq!(snapshot["recentCompletedTurn"]["id"], "last");
        assert_eq!(snapshot["recentCompletedTurn"]["status"], "completed");
        assert_eq!(snapshot["recentCompletedTurn"]["items"], json!([]));
    }
}

impl Stream {
    /// Identifies a revision within one lifetime of a conversation stream.
    fn position(&self) -> Value {
        json!({"streamId":self.id,"revision":self.revision})
    }
}
