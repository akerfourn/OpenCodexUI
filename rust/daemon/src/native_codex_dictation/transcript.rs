use std::io;
use std::time::{Duration, Instant};

use serde_json::Value;

const QUIET_PERIOD: Duration = Duration::from_millis(2500);

/// Tracks finalized speech segments separately from RPC acknowledgements.
#[derive(Default)]
pub(super) struct Transcript {
    thread_id: Option<String>,
    ready: bool,
    parts: Vec<String>,
    tail_pending: bool,
    input_finished: bool,
    quiet_deadline: Option<Instant>,
}

impl Transcript {
    /// Limits transcription events to the private thread returned by Codex.
    pub fn set_thread(&mut self, thread_id: &str) {
        self.thread_id = Some(thread_id.to_owned());
    }

    /// Reports whether the WebSocket opened, regardless of the start request acknowledgement.
    pub fn ready(&self) -> bool {
        self.ready
    }

    /// Starts quiet detection only once the final audio chunk was acknowledged.
    pub fn finish_input(&mut self, now: Instant) {
        self.input_finished = true;
        self.update_quiet(now);
    }

    /// Returns the next possible completion time for the finalized transcript.
    pub fn quiet_deadline(&self) -> Option<Instant> {
        self.quiet_deadline
    }

    /// Joins finalized segments using the existing composer insertion format.
    pub fn text(&self) -> String {
        self.parts.join(" ").trim().to_owned()
    }

    /// Processes both normalized relay events and experimental notifications passed through by Codex.
    pub fn observe(&mut self, frame: &Value, now: Instant) -> io::Result<()> {
        let method = frame["method"].as_str().unwrap_or_default();
        let params = &frame["params"];
        let (kind, data) = if matches!(method, "opencodex/chat/event" | "opencodex/source/event") {
            (
                params["kind"].as_str().unwrap_or_default(),
                &params["payload"],
            )
        } else {
            (method, params)
        };
        if matches!(kind, "turn.started" | "turn/started") {
            return Err(io::Error::other(
                "Codex attempted to start an agent turn during dictation; the isolated session was stopped.",
            ));
        }
        if self.thread_id.is_none() || self.thread_id.as_deref() != data["threadId"].as_str() {
            return Ok(());
        }
        match kind {
            "thread/realtime/started" | "realtime.started" => self.ready = true,
            "thread/realtime/error" | "realtime.error" => {
                return Err(io::Error::other(
                    data["message"]
                        .as_str()
                        .unwrap_or("Codex dictation failed."),
                ));
            }
            "thread/realtime/closed" | "realtime.closed" => {
                return Err(io::Error::other("Codex closed the transcription session."));
            }
            _ if data["role"] != "user" => {}
            "thread/realtime/transcript/delta" | "realtime.transcriptDelta" => {
                self.tail_pending = true;
                self.update_quiet(now);
            }
            "thread/realtime/transcript/done" | "realtime.transcriptDone" => {
                if let Some(text) = data["text"].as_str() {
                    self.parts.push(text.to_owned());
                    self.tail_pending = false;
                    self.update_quiet(now);
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Restarts the quiet interval whenever finalized user text extends the result.
    fn update_quiet(&mut self, now: Instant) {
        self.quiet_deadline = (self.input_finished && !self.parts.is_empty() && !self.tail_pending)
            .then(|| now + QUIET_PERIOD);
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn test_transcript_should_wait_for_final_user_segments_after_all_audio() {
        let now = Instant::now();
        let mut transcript = Transcript::default();
        transcript.set_thread("dictation");
        let notify = |kind, role, text| {
            json!({"method":"opencodex/source/event","params":{"kind":kind,"payload":{
                "threadId":"dictation","role":role,"text":text,
            }}})
        };
        transcript
            .observe(&notify("realtime.started", "", ""), now)
            .unwrap();
        transcript
            .observe(
                &notify("realtime.transcriptDone", "assistant", "Ignore"),
                now,
            )
            .unwrap();
        transcript
            .observe(&notify("realtime.transcriptDone", "user", "Un début"), now)
            .unwrap();
        assert!(transcript.ready());
        assert_eq!(transcript.quiet_deadline(), None);

        transcript.finish_input(now);
        assert_eq!(transcript.quiet_deadline(), Some(now + QUIET_PERIOD));
        transcript
            .observe(&notify("realtime.transcriptDelta", "user", "suite"), now)
            .unwrap();
        assert_eq!(transcript.quiet_deadline(), None);
        let next = now + Duration::from_secs(3);
        transcript
            .observe(&notify("realtime.transcriptDone", "user", "la suite"), next)
            .unwrap();

        assert_eq!(transcript.quiet_deadline(), Some(next + QUIET_PERIOD));
        assert_eq!(transcript.text(), "Un début la suite");
    }
}
