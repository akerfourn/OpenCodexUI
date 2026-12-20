use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, BufReader};
use std::process::{ChildStdin, ChildStdout, Command, Stdio};
use std::sync::mpsc::SyncSender;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::application_catalog::Source;
use crate::application_wire::{Endpoint, Incoming, spawn_text_reader};
use crate::child_process::{OwnedChild, ProcessInput, hide_window};
use crate::codex_session::write_line;
use crate::source_launch::Launch;
use crate::source_resources::Policy;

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
    process: SourceProcess,
    turns: BTreeSet<(String, String)>,
}

/// Keeps any host process group alive while the relay is being drained and reaped.
struct SourceProcess {
    child: OwnedChild,
    #[cfg(windows)]
    _job: Option<crate::source_resources::windows::Job>,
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

    /// Accepts diagnostics only from the process that still owns the source.
    pub fn current(&self, key: &SessionKey) -> bool {
        self.by_source
            .get(&key.source_id)
            .is_some_and(|session| session.generation == key.generation)
    }

    /// Reports local turn activity for lifecycle operations on this source only.
    pub fn source_has_active_turns(&self, source_id: &str) -> bool {
        self.by_source
            .get(source_id)
            .is_some_and(|session| !session.turns.is_empty())
    }

    /// Starts one source using the profile's transport settings and initialization preferences.
    pub fn open(
        &mut self,
        source: &Source,
        settings: &Value,
        client_name: &str,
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
        let policy = Policy::stored(source)?;
        let launch = policy.configure(Launch::resolve(source, settings)?)?;
        #[cfg(windows)]
        let job = crate::source_resources::windows::Job::for_policy(policy)?;
        let mut command = Command::new(std::env::current_exe()?);
        command
            .args(["--codex-stdio", "30000"])
            .arg(launch.executable)
            .args(launch.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(if mailbox.is_some() {
                Stdio::piped()
            } else {
                Stdio::inherit()
            });
        hide_window(&mut command);

        let mut child = OwnedChild(command.spawn()?);
        // The relay cannot start Codex until it receives the opening frame below.
        #[cfg(windows)]
        if let Some(job) = &job {
            job.assign(&child.0)?;
        }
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
                "clientInfo": {"name": client_name, "version": version.as_str().unwrap_or("unknown")},
                "experimentalApi": settings["experimentalApi"] == true,
                "posixPaths": source.paths()? == crate::source_paths::SourcePaths::Posix,
                "hostPaths": source.has_local_access(),
                "includeSourceVersion": true,
            },
        });
        write_line(&mut input, &opening.to_string())?;
        self.generation += 1;
        let key = SessionKey {
            source_id: source.id.clone(),
            generation: self.generation,
        };
        if let Some(sender) = &mailbox {
            let stderr = child
                .0
                .stderr
                .take()
                .ok_or_else(|| io::Error::other("Missing Codex diagnostic pipe."))?;
            spawn_text_reader(
                Endpoint::CodexStderr(key.clone()),
                sender.clone(),
                BufReader::new(stderr),
            )?;
        }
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
                process: SourceProcess {
                    child,
                    #[cfg(windows)]
                    _job: job,
                },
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
        if let Some(Session { process, input, .. }) = self.by_source.remove(source_id) {
            drop(input);
            reap(process, Instant::now() + CLOSE_TIMEOUT)?;
        }
        Ok(())
    }

    /// Closes all input pipes first so independent relays can shut down concurrently.
    pub fn stop(self) -> io::Result<()> {
        let processes: Vec<_> = self
            .by_source
            .into_values()
            .map(|session| {
                drop(session.input);
                session.process
            })
            .collect();
        let deadline = Instant::now() + CLOSE_TIMEOUT;
        let mut result = Ok(());
        for process in processes {
            result = result.and(reap(process, deadline));
        }
        result
    }
}

/// Waits for EOF-driven shutdown and bounds the wait if a relay stops responding.
fn reap(mut process: SourceProcess, deadline: Instant) -> io::Result<()> {
    while Instant::now() < deadline {
        if process.child.0.try_wait()?.is_some() {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(20));
    }
    process.child.terminate()?;
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        "The Codex relay did not shut down in time.",
    ))
}

/// Describes an invalid standalone source request.
fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}
