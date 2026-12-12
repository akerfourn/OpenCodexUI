use std::collections::BTreeMap;
use std::io;
use std::process::{ChildStderr, ChildStdout, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::child_process::{OwnedChild, ProcessInput, hide_window};

// The worker allows two seconds for a forced close after trying EOF.
const SHUTDOWN_GRACE: Duration = Duration::from_millis(1500);

struct Process {
    handle: String,
    input: ProcessInput,
    child: OwnedChild,
    stdout_closed: bool,
    stderr_closed: bool,
}

/// Owns desktop Codex relays and their source-specific lifetimes.
#[derive(Default)]
pub(crate) struct ManagedCodex {
    by_source: BTreeMap<String, Process>,
}

impl ManagedCodex {
    /// Starts the already resolved source launcher and installs its independent output readers.
    pub fn open(
        &mut self,
        params: &Value,
        readers: impl FnOnce(&str, ChildStdout, ChildStderr) -> io::Result<()>,
        written: impl FnMut(u64, io::Result<()>) -> bool + Send + 'static,
    ) -> io::Result<()> {
        let (source, handle) = identity(params)?;
        if self.by_source.contains_key(source) || self.owns(handle) {
            return Err(invalid("The Codex source already has a session."));
        }
        let executable = params["command"]
            .as_str()
            .ok_or_else(|| invalid("Expected a source executable."))?;
        let args = params["args"]
            .as_array()
            .ok_or_else(|| invalid("Expected source arguments."))?;
        let mut command = Command::new(executable);
        for arg in args {
            command.arg(
                arg.as_str()
                    .ok_or_else(|| invalid("Expected source arguments."))?,
            );
        }
        if let Some(directory) = params["cwd"].as_str() {
            command.current_dir(directory);
        }
        if let Some(environment) = params["env"].as_object() {
            command.env_clear();
            for (name, value) in environment {
                if let Some(value) = value.as_str() {
                    command.env(name, value);
                }
            }
        }
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        hide_window(&mut command);
        let mut child = OwnedChild(command.spawn()?);
        let input = child
            .0
            .stdin
            .take()
            .ok_or_else(|| io::Error::other("Missing relay input."))?;
        let stdout = child
            .0
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("Missing relay output."))?;
        let stderr = child
            .0
            .stderr
            .take()
            .ok_or_else(|| io::Error::other("Missing relay diagnostics."))?;
        readers(handle, stdout, stderr)?;
        let input = ProcessInput::spawn(input, 1, written)?;
        self.by_source.insert(
            source.to_owned(),
            Process {
                handle: handle.to_owned(),
                input,
                child,
                stdout_closed: false,
                stderr_closed: false,
            },
        );
        Ok(())
    }

    /// Queues a write without holding up other sources and services on a full pipe.
    pub fn send(&self, id: u64, params: &Value) -> io::Result<()> {
        let (source, handle) = identity(params)?;
        let process = self
            .by_source
            .get(source)
            .filter(|process| process.handle == handle)
            .ok_or_else(|| invalid("The Codex source session is no longer active."))?;
        process.input.submit(id, params["frame"].to_string())
    }

    /// Reaps the exact source generation before acknowledging the close.
    pub fn close(&mut self, params: &Value) -> io::Result<()> {
        let (source, handle) = identity(params)?;
        if self
            .by_source
            .get(source)
            .is_some_and(|process| process.handle == handle)
        {
            let process = self
                .by_source
                .remove(source)
                .expect("matched source generation");
            stop_process(process)?;
        }
        Ok(())
    }

    /// Filters output from a retired source after a restart.
    pub fn owns(&self, handle: &str) -> bool {
        self.by_source
            .values()
            .any(|process| process.handle == handle)
    }

    /// Delivers close only after both diagnostic and protocol output have drained.
    pub fn output_closed(&mut self, handle: &str, stderr: bool) -> io::Result<Option<ExitStatus>> {
        let source = self.by_source.iter_mut().find_map(|(source, process)| {
            if process.handle != handle {
                return None;
            }
            if stderr {
                process.stderr_closed = true;
            } else {
                process.stdout_closed = true;
            }
            (process.stderr_closed && process.stdout_closed).then(|| source.clone())
        });
        let Some(source) = source else {
            return Ok(None);
        };
        let process = self
            .by_source
            .remove(&source)
            .expect("matched source generation");
        stop_process(process).map(Some)
    }

    /// Shuts down independent relays concurrently by closing their input first.
    pub fn stop(self) -> io::Result<()> {
        let children: Vec<_> = self
            .by_source
            .into_values()
            .map(|process| {
                drop(process.input);
                process.child
            })
            .collect();
        let deadline = Instant::now() + SHUTDOWN_GRACE;
        let mut result = Ok(());
        for child in children {
            result = result.and(reap(child, deadline).map(|_| ()));
        }
        result
    }
}

/// Validates the correlation keys of the worker-only protocol.
fn identity(params: &Value) -> io::Result<(&str, &str)> {
    let source = params["sourceId"]
        .as_str()
        .filter(|id| !id.is_empty())
        .ok_or_else(|| invalid("Expected a Codex source ID."))?;
    let handle = params["handle"]
        .as_str()
        .filter(|id| !id.is_empty())
        .ok_or_else(|| invalid("Expected a source session handle."))?;
    Ok((source, handle))
}

/// Signals EOF to the relay before waiting for its launcher.
fn stop_process(process: Process) -> io::Result<ExitStatus> {
    drop(process.input);
    reap(process.child, Instant::now() + SHUTDOWN_GRACE)
}

/// Bounds the wait and terminates only the owned launcher if graceful shutdown stalls.
fn reap(mut child: OwnedChild, deadline: Instant) -> io::Result<ExitStatus> {
    while Instant::now() < deadline {
        if let Some(status) = child.0.try_wait()? {
            return Ok(status);
        }
        thread::sleep(Duration::from_millis(20));
    }
    child.terminate()
}

/// Describes malformed requests from the private worker.
fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}
