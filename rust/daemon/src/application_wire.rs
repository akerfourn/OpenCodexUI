use std::io::{self, BufRead, Write};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender};
use std::thread;
use std::time::Instant;

use serde_json::{Value, json};

use crate::application_codex::SessionKey;
use crate::codex_session::write_line;
use crate::native_sessions::NativeCall;

#[derive(Clone)]
pub(crate) enum Endpoint {
    Desktop,
    Worker,
    Cache,
    Codex(SessionKey),
    CodexStderr(SessionKey),
    ManagedCodex { handle: String, stderr: bool },
    ManagedCodexWrite(u64),
    NativeCall(Box<NativeCall>),
    RemoteChat(Box<crate::native_remote_access::chat::ReadCall>),
    NativeOutput,
}

pub(crate) struct Incoming {
    pub endpoint: Endpoint,
    pub message: io::Result<Option<Value>>,
}

/// Delivers an application event to the established desktop connection.
pub(crate) fn send_event(output: impl Write, event: Value) -> io::Result<()> {
    send(
        output,
        &json!({ "kind": "notice", "notice": { "type": "event", "event": event } }),
    )
}

/// Delivers an individual pipe's input in order while the other side may also send frames.
pub(crate) fn spawn_reader<R: BufRead>(
    endpoint: Endpoint,
    sender: SyncSender<Incoming>,
    open: impl FnOnce() -> R + Send + 'static,
) -> io::Result<()> {
    thread::Builder::new().spawn(move || {
        let mut input = open();
        let mut line = String::new();
        loop {
            line.clear();
            let message = input.read_line(&mut line).and_then(|count| {
                if count == 0 {
                    return Ok(None);
                }
                serde_json::from_str(&line)
                    .map(Some)
                    .map_err(io::Error::other)
            });
            let finished = !matches!(message, Ok(Some(_)));
            if sender
                .send(Incoming {
                    endpoint: endpoint.clone(),
                    message,
                })
                .is_err()
                || finished
            {
                break;
            }
        }
    })?;
    Ok(())
}

/// Preserves source output lines and reports EOF independently for each stream.
pub(crate) fn spawn_source_reader(
    handle: &str,
    stderr: bool,
    sender: SyncSender<Incoming>,
    input: impl BufRead + Send + 'static,
) -> io::Result<()> {
    let endpoint = Endpoint::ManagedCodex {
        handle: handle.to_owned(),
        stderr,
    };
    spawn_text_reader(endpoint, sender, input)
}

/// Routes source diagnostics as text independently from its JSON-RPC pipe.
pub(crate) fn spawn_text_reader(
    endpoint: Endpoint,
    sender: SyncSender<Incoming>,
    mut input: impl BufRead + Send + 'static,
) -> io::Result<()> {
    thread::Builder::new().spawn(move || {
        let mut line = Vec::new();
        loop {
            line.clear();
            let message = input
                .read_until(b'\n', &mut line)
                .map(|size| (size != 0).then(|| json!(String::from_utf8_lossy(&line))));
            let finished = !matches!(message, Ok(Some(_)));
            if sender
                .send(Incoming {
                    endpoint: endpoint.clone(),
                    message,
                })
                .is_err()
                || finished
            {
                break;
            }
        }
    })?;
    Ok(())
}

/// Reports a connection closing independently from the contents of its last frame.
pub(crate) fn receive(
    messages: &Receiver<Incoming>,
    deadline: Option<Instant>,
) -> io::Result<Incoming> {
    if let Some(deadline) = deadline {
        let now = Instant::now();
        let timed_out = || {
            io::Error::new(
                io::ErrorKind::TimedOut,
                "The compatibility worker did not open the profile in time.",
            )
        };
        if now >= deadline {
            return Err(timed_out());
        }
        return messages
            .recv_timeout(deadline - now)
            .map_err(|error| match error {
                RecvTimeoutError::Timeout => timed_out(),
                RecvTimeoutError::Disconnected => invalid("Desktop backend pipes closed."),
            });
    }
    messages
        .recv()
        .map_err(|_| invalid("Desktop backend pipes closed."))
}

/// Encodes a reply without a result field when the desktop operation returns void.
pub(crate) fn response(id: u64, reply: Result<Option<Value>, &str>) -> Value {
    match reply {
        Ok(Some(value)) => json!({ "kind": "response", "id": id, "ok": true, "result": value }),
        Ok(None) => json!({ "kind": "response", "id": id, "ok": true }),
        Err(message) => json!({ "kind": "response", "id": id, "ok": false, "message": message }),
    }
}

/// Returns storage failures to the origin without tearing down still-valid requests.
pub(crate) fn reply_to_io(
    writer: impl Write,
    id: u64,
    result: io::Result<Option<Value>>,
) -> io::Result<()> {
    match result {
        Ok(value) => send(writer, &response(id, Ok(value))),
        Err(error) => send(writer, &response(id, Err(&error.to_string()))),
    }
}

/// Reads the correlation ID supplied by a side of the private connection.
pub(crate) fn request_id(frame: &Value) -> io::Result<u64> {
    frame["id"]
        .as_u64()
        .ok_or_else(|| invalid("Expected a desktop backend request ID."))
}

/// Writes and flushes a complete frame.
pub(crate) fn send(output: impl Write, frame: &Value) -> io::Result<()> {
    write_line(output, &frame.to_string())
}

/// Describes an invalid startup or wire message.
pub(crate) fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
