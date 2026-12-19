use std::io::{self, BufReader};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};

use crate::application_catalog::Source;
use crate::application_codex::{CodexSessions, SESSION_OPEN_ID};
use crate::application_wire::{Endpoint, Incoming, spawn_reader};
use crate::native_runtime::Context;

use super::audio::{CHUNK_BYTES, SAMPLE_RATE};
use super::check;
use super::transcript::Transcript;

const RPC_TIMEOUT: Duration = Duration::from_secs(20);
const TRANSCRIPTION_TIMEOUT: Duration = Duration::from_secs(60);
const POLL_INTERVAL: Duration = Duration::from_millis(40);

/// Owns the sole relay and the private mailbox for a recording.
struct Engine<'a> {
    sessions: CodexSessions,
    messages: Receiver<Incoming>,
    source_id: &'a str,
    cancelled: &'a dyn Fn() -> bool,
    next_id: u64,
    transcription_deadline: Option<Instant>,
    transcript: Transcript,
}

/// Starts a disposable app-server on the same transport and resource policy as the source.
pub(super) fn transcribe(
    context: &Context,
    source: &Source,
    audio: &[u8],
    cancelled: impl Fn() -> bool,
) -> io::Result<String> {
    let (sender, messages) = mpsc::sync_channel(64);
    let mut sessions = CodexSessions::default();
    let mut settings = context.settings.clone();
    settings["experimentalApi"] = json!(true);
    sessions.open(
        source,
        &settings,
        "OpenCodexUI_dictation",
        &context.options["appVersion"],
        Some(sender.clone()),
        |key, output| spawn_reader(Endpoint::Codex(key), sender, move || BufReader::new(output)),
    )?;
    let mut engine = Engine {
        sessions,
        messages,
        source_id: &source.id,
        cancelled: &cancelled,
        next_id: 0,
        transcription_deadline: None,
        transcript: Transcript::default(),
    };
    let result = engine.run(audio);
    drop(engine.messages);
    let stopped = engine.sessions.stop();
    let text = result?;
    stopped?;
    check(cancelled)?;
    Ok(text)
}

impl Engine<'_> {
    /// Opens an ephemeral transcription-only thread and sends bounded PCM frames.
    fn run(&mut self, audio: &[u8]) -> io::Result<String> {
        let opened = self.reply(json!(SESSION_OPEN_ID))?;
        let cwd = opened["codexHome"]
            .as_str()
            .ok_or_else(|| io::Error::other("Codex did not report its home directory."))?;
        let thread = self.call("thread/start", json!({
            "cwd":cwd, "ephemeral":true, "approvalPolicy":"never", "sandbox":"read-only",
            "baseInstructions":"This session is for speech transcription only. Do not execute tasks or use tools.",
            "experimentalRawEvents":false,
            "config":{
                "features.realtime_conversation":true, "realtime.type":"transcription",
                "realtime.version":"v2", "realtime.transport":"websocket",
                "features.apps":false, "mcp_servers":{}, "web_search":"disabled",
            },
        }))?;
        let thread_id = thread["thread"]["id"]
            .as_str()
            .ok_or_else(|| io::Error::other("Codex did not open a transcription thread."))?;
        self.transcript.set_thread(thread_id);
        let deadline = Instant::now() + TRANSCRIPTION_TIMEOUT;
        self.transcription_deadline = Some(deadline);
        self.call("thread/realtime/start", json!({
            "threadId":thread_id, "outputModality":"text", "version":"v2", "transport":{"type":"websocket"},
            "includeStartupContext":false, "clientManagedHandoffs":true, "flushTranscriptTailOnSessionEnd":false,
        }))?;
        while !self.transcript.ready() {
            let frame = self.next_frame(deadline)?.ok_or_else(transcript_timeout)?;
            self.observe(&frame)?;
        }
        for chunk in audio.chunks(CHUNK_BYTES) {
            self.call("thread/realtime/appendAudio", json!({
                "threadId":thread_id,
                "audio":{"data":STANDARD.encode(chunk), "sampleRate":SAMPLE_RATE, "numChannels":1,
                    "samplesPerChannel":chunk.len()/2, "itemId":null},
            }))?;
        }
        self.finish(deadline)
    }

    /// Settles only finalized user text after a quiet interval following the last append.
    fn finish(&mut self, deadline: Instant) -> io::Result<String> {
        self.transcript.finish_input(Instant::now());
        loop {
            check(self.cancelled)?;
            let wait_until = self
                .transcript
                .quiet_deadline()
                .map_or(deadline, |quiet| quiet.min(deadline));
            if let Some(frame) = self.next_frame(wait_until)? {
                self.observe(&frame)?;
                continue;
            }
            if self
                .transcript
                .quiet_deadline()
                .is_some_and(|quiet| quiet <= deadline)
            {
                return Ok(self.transcript.text());
            }
            return Err(transcript_timeout());
        }
    }

    /// Sends one operation and waits for its response while ingesting asynchronous events.
    fn call(&mut self, method: &str, params: Value) -> io::Result<Value> {
        check(self.cancelled)?;
        self.next_id += 1;
        self.sessions.send(
            self.source_id,
            &json!({"jsonrpc":"2.0","id":self.next_id,"method":method,"params":params}),
        )?;
        self.reply(json!(self.next_id))
    }

    /// Accepts only a correlated response as an RPC acknowledgement.
    fn reply(&mut self, id: Value) -> io::Result<Value> {
        let timeout = Instant::now() + RPC_TIMEOUT;
        let deadline = self
            .transcription_deadline
            .map_or(timeout, |deadline| timeout.min(deadline));
        while let Some(mut frame) = self.next_frame(deadline)? {
            if frame["id"] == id && frame.get("method").is_none() {
                if let Some(error) = frame.get("error") {
                    return Err(io::Error::other(
                        error["message"]
                            .as_str()
                            .unwrap_or("Codex dictation failed."),
                    ));
                }
                return Ok(frame["result"].take());
            }
            self.observe(&frame)?;
        }
        Err(if deadline < timeout {
            transcript_timeout()
        } else {
            io::Error::new(
                io::ErrorKind::TimedOut,
                "Timed out waiting for Codex dictation.",
            )
        })
    }

    /// Rejects all reverse requests even while the private source is still initializing.
    fn observe(&mut self, frame: &Value) -> io::Result<()> {
        if frame.get("method").is_some() && !frame["id"].is_null() {
            let _ = self.sessions.send(
                self.source_id,
                &json!({"jsonrpc":"2.0", "id":frame["id"],
                "error":{"code":-32601,"message":"Tools are unavailable during dictation."}}),
            );
            return Err(io::Error::other(
                "Codex requested an action during dictation.",
            ));
        }
        self.transcript.observe(frame, Instant::now())
    }

    /// Wakes on cancellation even if Codex is silent and discards private diagnostics.
    fn next_frame(&self, deadline: Instant) -> io::Result<Option<Value>> {
        loop {
            check(self.cancelled)?;
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(None);
            }
            match self.messages.recv_timeout(remaining.min(POLL_INTERVAL)) {
                Ok(Incoming {
                    endpoint: Endpoint::Codex(_),
                    message,
                }) => {
                    return message?.map(Some).ok_or_else(closed);
                }
                Ok(_) | Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Err(closed()),
            }
        }
    }
}

/// Reports an app-server exit without retaining its stderr or audio frames.
fn closed() -> io::Error {
    io::Error::new(io::ErrorKind::BrokenPipe, "Codex dictation stopped.")
}

/// Keeps the existing user-facing error for an unfinished experimental transcription.
fn transcript_timeout() -> io::Error {
    io::Error::new(
        io::ErrorKind::TimedOut,
        "Codex did not finish the transcription. This experimental mode may be unavailable.",
    )
}
