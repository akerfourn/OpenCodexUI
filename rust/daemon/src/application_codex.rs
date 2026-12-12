use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, ChildStdout, Command, Stdio};
use std::sync::mpsc::SyncSender;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::application_catalog::Source;
use crate::application_wire::{Endpoint, Incoming};
use crate::child_process::{OwnedChild, ProcessInput, hide_window};
use crate::codex_session::write_line;

pub(crate) const SESSION_OPEN_ID: &str = "opencodex-session-open";
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_SESSIONS: usize = 16;

/// Identifies one session even when the same source is reopened after a disconnect.
#[derive(Clone)]
pub(crate) struct SessionKey {
    pub source_id: String,
    generation: u64,
}

struct Session {
    generation: u64,
    input: SessionInput,
    child: OwnedChild,
    turns: BTreeSet<(String, String)>,
}

enum SessionInput {
    Direct(ChildStdin),
    Queued(ProcessInput),
}

/// Owns the relay processes associated with one standalone application connection.
#[derive(Default)]
pub(crate) struct CodexSessions {
    by_source: BTreeMap<String, Session>,
    generation: u64,
}

impl CodexSessions {
    /// Reports whether a source already has a relay on this application connection.
    pub fn contains(&self, source_id: &str) -> bool {
        self.by_source.contains_key(source_id)
    }

    /// Reports local turn activity for lifecycle operations on this source only.
    pub fn source_has_active_turns(&self, source_id: &str) -> bool {
        self.by_source
            .get(source_id)
            .is_some_and(|session| !session.turns.is_empty())
    }

    /// Starts one local source using the profile's executable and current initialization preferences.
    pub fn open(
        &mut self,
        source: &Source,
        settings: &Value,
        version: &Value,
        mailbox: Option<SyncSender<Incoming>>,
        output: impl FnOnce(SessionKey, ChildStdout) -> io::Result<()>,
    ) -> io::Result<Value> {
        if self.by_source.contains_key(&source.id) {
            return Err(invalid("The Codex source already has a session."));
        }
        if self.by_source.len() >= MAX_SESSIONS {
            return Err(io::Error::other("Too many active Codex sources."));
        }
        let (executable, args) = resolve_command(source, settings)?;
        let mut command = Command::new(std::env::current_exe()?);
        command
            .args(["--codex-stdio", "30000"])
            .arg(executable)
            .args(args)
            .arg("app-server")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        hide_window(&mut command);

        let mut child = OwnedChild(command.spawn()?);
        let mut input = child
            .0
            .stdin
            .take()
            .ok_or_else(|| io::Error::other("Missing Codex relay input."))?;
        let stdout = child
            .0
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("Missing Codex relay output."))?;
        let opening = json!({
            "jsonrpc": "2.0", "id": SESSION_OPEN_ID, "method": "opencodex/session/open",
            "params": {
                "protocolVersion": 1,
                "clientInfo": {"name": "OpenCodexUI", "version": version.as_str().unwrap_or("unknown")},
                "experimentalApi": settings["experimentalApi"] == true,
            },
        });
        write_line(&mut input, &opening.to_string())?;
        self.generation += 1;
        let key = SessionKey {
            source_id: source.id.clone(),
            generation: self.generation,
        };
        let input = match mailbox {
            Some(sender) => {
                let key = key.clone();
                SessionInput::Queued(ProcessInput::spawn(input, 16, move |_, result| {
                    if let Err(error) = result {
                        let _ = sender.send(Incoming {
                            endpoint: Endpoint::Codex(key.clone()),
                            message: Err(error),
                        });
                        return false;
                    }
                    true
                })?)
            }
            None => SessionInput::Direct(input),
        };
        output(key, stdout)?;
        self.by_source.insert(
            source.id.clone(),
            Session {
                generation: self.generation,
                input,
                child,
                turns: BTreeSet::new(),
            },
        );
        Ok(json!({ "sourceId": source.id, "openRequestId": SESSION_OPEN_ID }))
    }

    /// Forwards one already formed client frame on the selected source's private pipe.
    pub fn send(&mut self, source_id: &str, frame: &Value) -> io::Result<()> {
        if frame["jsonrpc"] != "2.0" {
            return Err(invalid("Expected a JSON-RPC 2.0 Codex frame."));
        }
        let session = self
            .by_source
            .get_mut(source_id)
            .ok_or_else(|| invalid("The Codex source does not have a session."))?;
        match &mut session.input {
            SessionInput::Direct(input) => write_line(input, &frame.to_string()),
            SessionInput::Queued(input) => input.submit(0, frame.to_string()),
        }
    }

    /// Tracks active turns and filters output from previous sessions of the same source.
    pub fn receive(&mut self, key: &SessionKey, frame: &Value) -> bool {
        let Some(session) = self
            .by_source
            .get_mut(&key.source_id)
            .filter(|session| session.generation == key.generation)
        else {
            return false;
        };
        if frame["method"] == "opencodex/chat/event" {
            let event = &frame["params"];
            let payload = &event["payload"];
            if let (Some(thread), Some(turn)) =
                (payload["threadId"].as_str(), payload["turn"]["id"].as_str())
            {
                let identity = (thread.to_owned(), turn.to_owned());
                match event["kind"].as_str() {
                    Some("turn.started") => {
                        session.turns.insert(identity);
                    }
                    Some("turn.completed") => {
                        session.turns.remove(&identity);
                    }
                    _ => {}
                }
            }
        }
        true
    }

    /// Reports whether a standalone session still has an active turn.
    pub fn has_active_turns(&self) -> bool {
        self.by_source
            .values()
            .any(|session| !session.turns.is_empty())
    }

    /// Retires only the source connection that produced the close or read error.
    pub fn disconnected(&mut self, key: &SessionKey) -> io::Result<bool> {
        if !self
            .by_source
            .get(&key.source_id)
            .is_some_and(|session| session.generation == key.generation)
        {
            return Ok(false);
        }
        self.close(&key.source_id)?;
        Ok(true)
    }

    /// Releases the relay so it can close its Codex child before being reaped.
    pub fn close(&mut self, source_id: &str) -> io::Result<()> {
        if let Some(Session { child, input, .. }) = self.by_source.remove(source_id) {
            drop(input);
            reap(child, Instant::now() + CLOSE_TIMEOUT)?;
        }
        Ok(())
    }

    /// Closes all input pipes first so independent relays can shut down concurrently.
    pub fn stop(self) -> io::Result<()> {
        let children: Vec<_> = self
            .by_source
            .into_values()
            .map(|session| {
                drop(session.input);
                session.child
            })
            .collect();
        let deadline = Instant::now() + CLOSE_TIMEOUT;
        let mut result = Ok(());
        for child in children {
            result = result.and(reap(child, deadline));
        }
        result
    }
}

/// Waits for EOF-driven shutdown and bounds the wait if a relay stops responding.
fn reap(mut child: OwnedChild, deadline: Instant) -> io::Result<()> {
    while Instant::now() < deadline {
        if child.0.try_wait()?.is_some() {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(20));
    }
    child.terminate()?;
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        "The Codex relay did not shut down in time.",
    ))
}

/// Builds argv directly and preserves resource restrictions on sources that need the compatibility launcher.
fn resolve_command(source: &Source, settings: &Value) -> io::Result<(OsString, Vec<String>)> {
    if source.kind != "local" || !source.settings["resources"].is_null() {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "This Codex source requires the desktop compatibility launcher.",
        ));
    }
    let command = settings["codexCommand"]
        .as_str()
        .map(str::trim)
        .unwrap_or_default();
    let command = if command.is_empty() { "codex" } else { command };
    if Path::new(command).is_absolute() && Path::new(command).is_file() {
        return Ok((command.into(), Vec::new()));
    }
    let mut parts = split_command(command)?.into_iter();
    let executable = parts
        .next()
        .ok_or_else(|| invalid("Codex command is empty."))?;
    let executable = if executable == "codex" {
        default_executable()
    } else {
        executable.into()
    };
    Ok((executable, parts.collect()))
}

/// Handles quoted executable paths and arguments without interpreting shell syntax.
fn split_command(command: &str) -> io::Result<Vec<String>> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut quote = None;
    for character in command.chars() {
        match quote {
            Some(delimiter) if character == delimiter => quote = None,
            Some(_) => current.push(character),
            None if matches!(character, '\'' | '"') => quote = Some(character),
            None if character.is_whitespace() => {
                if !current.is_empty() {
                    parts.push(std::mem::take(&mut current));
                }
            }
            None => current.push(character),
        }
    }
    if quote.is_some() {
        return Err(invalid("Codex command contains an unclosed quote."));
    }
    if !current.is_empty() {
        parts.push(current);
    }
    Ok(parts)
}

/// Checks the configured override and standard native Windows shim before the system PATH.
fn default_executable() -> OsString {
    if let Some(overridden) = std::env::var_os("OPENCODEX_CODEX_COMMAND") {
        return overridden;
    }
    if cfg!(windows) {
        for (variable, directory) in [("LOCALAPPDATA", "Volta"), ("USERPROFILE", ".volta")] {
            if let Some(profile) = std::env::var_os(variable) {
                let bin = PathBuf::from(profile).join(directory).join("bin");
                for executable in ["codex.exe", "codex.cmd"] {
                    let candidate = bin.join(executable);
                    if candidate.is_file() {
                        return candidate.into();
                    }
                }
            }
        }
    }
    "codex".into()
}

/// Describes an invalid standalone source request.
fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}
