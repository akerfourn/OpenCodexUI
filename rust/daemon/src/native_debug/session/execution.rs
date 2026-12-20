use std::io;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::application_wire::invalid;
use crate::native_debug::dap::Connection;

use super::{Channel, Session, State};

impl Session {
    /// Routes a command to the debuggee channel and retains the current pause epoch.
    pub fn execute(&self, action: &Value) -> io::Result<Option<Value>> {
        match action["kind"].as_str() {
            Some("stop") => {
                self.stop(None);
                self.wait_stop();
                Ok(None)
            }
            Some("clearConsole") => {
                self.change(|state| {
                    state.snapshot["output"] = json!([]);
                    state.output_due = None;
                });
                Ok(None)
            }
            Some("control") => {
                self.control(action)?;
                Ok(None)
            }
            Some("threads" | "stack" | "scopes" | "variables" | "evaluate" | "source") => {
                self.query(action).map(Some)
            }
            _ => Err(invalid("Unknown debugger command.")),
        }
    }

    /// Preserves a newer pause that may arrive before the control operation is acknowledged.
    fn control(&self, action: &Value) -> io::Result<()> {
        let command = match action["command"].as_str() {
            Some("pause") => "pause",
            Some("continue") => "continue",
            Some("next") => "next",
            Some("stepIn") => "stepIn",
            Some("stepOut") => "stepOut",
            _ => return Err(invalid("Unknown debugger control command.")),
        };
        let connection = {
            let state = self.state.lock().unwrap();
            let required = if command == "pause" {
                "running"
            } else {
                "paused"
            };
            if state.snapshot["state"] != required {
                return Err(invalid(
                    "This debugger command is unavailable in the current state.",
                ));
            }
            target_connection(&state)?
        };
        connection.call(
            command,
            json!({"threadId":action["threadId"],"singleThread":false}),
        )?;
        Ok(())
    }

    /// Checks the selected pause before and after the target RPC.
    fn query(&self, action: &Value) -> io::Result<Value> {
        let kind = action["kind"].as_str().unwrap_or_default();
        let epoch = action["epoch"].as_u64().ok_or_else(expired)?;
        let connection = {
            let state = self.state.lock().unwrap();
            require_pause(&state, epoch)?;
            target_connection(&state)?
        };
        let (command, mut args) = match kind {
            "threads" => ("threads", json!({})),
            "stack" => (
                "stackTrace",
                json!({"threadId":action["threadId"],"startFrame":0,"levels":100}),
            ),
            "scopes" => ("scopes", json!({"frameId":action["frameId"]})),
            "variables" => (
                "variables",
                json!({"variablesReference":action["reference"],"start":action["start"].as_u64().unwrap_or(0),"count":100}),
            ),
            "evaluate" => (
                "evaluate",
                json!({"expression":truncate(action["expression"].as_str().unwrap_or_default(),16384),
                "frameId":action["frameId"],"context":action["context"]}),
            ),
            "source" => (
                "source",
                json!({"source":action["source"],"sourceReference":action["source"]["sourceReference"].as_u64().unwrap_or(0)}),
            ),
            _ => return Err(invalid("Unknown debugger query.")),
        };
        if command == "variables" && matches!(action["filter"].as_str(), Some("indexed" | "named"))
        {
            args["filter"] = action["filter"].clone();
        }
        if command == "evaluate" && !matches!(action["context"].as_str(), Some("watch" | "repl")) {
            return Err(invalid("Unknown debugger evaluation context."));
        }
        let result = connection.call(command, args)?;
        let mut state = self.state.lock().unwrap();
        require_pause(&state, epoch)?;
        if command == "source"
            && result["content"]
                .as_str()
                .is_some_and(|text| text.encode_utf16().count() > 2 * 1024 * 1024)
        {
            return Err(invalid("Debug source exceeds the 2 MiB editor limit."));
        }
        if command == "evaluate" && action["context"] == "repl" {
            state.record_output(json!({"category":"input","text":action["expression"]}));
            state.record_output(json!({"category":"result","text":result["result"]}));
        }
        Ok(result)
    }

    /// Projects adapter lifecycle and execution events, dropping telemetry.
    pub(super) fn event(&self, channel: Channel, event: &Value) {
        let kind = event["event"].as_str().unwrap_or_default();
        let body = &event["body"];
        if channel == Channel::Root && !matches!(kind, "initialized" | "output" | "terminated") {
            return;
        }
        if kind == "terminated" {
            self.stop(None);
            return;
        }
        if kind == "output" {
            if body["category"] != "telemetry" {
                let mut output = json!({"category":body["category"].as_str().unwrap_or("console"),"text":body["output"].as_str().unwrap_or_default()});
                for field in ["source", "line", "column"] {
                    if let Some(value) = body.get(field) {
                        output[field] = value.clone();
                    }
                }
                self.output(output);
            }
            return;
        }
        let mut state = self.state.lock().unwrap();
        if !state.live() {
            return;
        }
        match kind {
            "initialized" => {
                state.initialized[channel as usize] = true;
                self.changed.notify_all();
                return;
            }
            "stopped" => {
                state.snapshot["state"] = json!("paused");
                state.increment_epoch();
                state.snapshot["reason"] = json!(
                    body["description"]
                        .as_str()
                        .or_else(|| body["reason"].as_str())
                        .unwrap_or("Paused")
                );
                if let Some(thread) = body["threadId"].as_u64() {
                    state.snapshot["threadId"] = json!(thread);
                } else {
                    state.snapshot.as_object_mut().unwrap().remove("threadId");
                }
            }
            "continued" => {
                state.snapshot["state"] = json!("running");
                state.increment_epoch();
            }
            "thread" if body["reason"] == "started" && body["threadId"].is_number() => {
                state.snapshot["threadId"] = body["threadId"].clone();
            }
            "exited" => {
                if let Some(code) = body["exitCode"].as_i64().filter(|code| *code != 0) {
                    state.snapshot["error"] = json!(format!(
                        "Debug target exited with code {code}. See the debug console."
                    ));
                }
            }
            "capabilities" => {
                if let Some(capabilities) = body["capabilities"].as_object() {
                    state.snapshot["capabilities"]
                        .as_object_mut()
                        .unwrap()
                        .extend(capabilities.clone());
                }
            }
            "breakpoint" => state.update_breakpoint(body),
            _ => return,
        }
        drop(state);
        (self.publish)();
    }

    /// Adds console output to the bounded history for the next snapshot flush.
    pub(super) fn output(&self, output: Value) {
        let mut state = self.state.lock().unwrap();
        if state.live() {
            state.record_output(output);
            self.changed.notify_all();
        }
    }
}

impl State {
    /// Batches console traffic while uniquely identifying retained entries.
    fn record_output(&mut self, mut output: Value) {
        self.output_sequence += 1;
        output["id"] = json!(self.output_sequence);
        output["text"] = json!(truncate(output["text"].as_str().unwrap_or_default(), 4096));
        let entries = self.snapshot["output"].as_array_mut().unwrap();
        entries.push(output);
        if entries.len() > 300 {
            entries.drain(..entries.len() - 300);
        }
        self.output_due
            .get_or_insert_with(|| Instant::now() + Duration::from_millis(50));
    }
}

/// Accepts only references belonging to the current suspended epoch.
fn require_pause(state: &State, epoch: u64) -> io::Result<()> {
    if state.snapshot["state"] == "paused" && state.snapshot["epoch"] == epoch {
        Ok(())
    } else {
        Err(expired())
    }
}

/// Distinguishes expired debugger references from DAP or process errors.
fn expired() -> io::Error {
    invalid("Debug execution context expired; select the current paused frame.")
}

/// Returns the execution channel without making the launcher a valid frame endpoint.
fn target_connection(state: &State) -> io::Result<Arc<Connection>> {
    state.channels[Channel::Target as usize]
        .clone()
        .ok_or_else(|| invalid("Debug target is not connected."))
}

/// Applies the same UTF-16 limits as the renderer without splitting a Unicode scalar.
fn truncate(value: &str, limit: usize) -> &str {
    let mut count = 0;
    for (offset, item) in value.char_indices() {
        count += item.len_utf16();
        if count > limit {
            return &value[..offset];
        }
    }
    value
}
