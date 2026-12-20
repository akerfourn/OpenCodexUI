use std::ffi::OsString;
use std::io;
use std::process::{ChildStdin, ChildStdout, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::child_process::{OwnedChild, hide_window};
use crate::codex_session::write_line;

const SHUTDOWN_GRACE: Duration = Duration::from_secs(3);
const STARTUP_GRACE: Duration = Duration::from_secs(10);
const MAX_PENDING: usize = 32;

struct Launch {
    executable: OsString,
    entrypoint: OsString,
}

struct Process {
    child: OwnedChild,
    input: ChildStdin,
    deadline: Instant,
}

/// Starts the compatibility runtime only when a desktop request still needs it.
pub(crate) struct ApplicationWorker {
    launch: Option<Launch>,
    process: Option<Process>,
    pending: Vec<Value>,
    ready: bool,
}

impl ApplicationWorker {
    /// Accepts a runtime and entry point for desktop compatibility or no arguments for Rust alone.
    pub fn from_args(mut args: impl Iterator<Item = OsString>) -> io::Result<Self> {
        let launch = match (args.next(), args.next(), args.next()) {
            (None, None, None) => None,
            (Some(executable), Some(entrypoint), None) => Some(Launch {
                executable,
                entrypoint,
            }),
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Expected both a compatibility runtime and entry point.",
                ));
            }
        };
        Ok(Self {
            launch,
            process: None,
            pending: Vec::new(),
            ready: false,
        })
    }

    /// Indicates whether requests may invoke compatibility services.
    pub fn configured(&self) -> bool {
        self.launch.is_some()
    }

    /// Distinguishes a live or starting worker from an untouched fallback.
    pub fn started(&self) -> bool {
        self.process.is_some()
    }

    /// Indicates that the compatibility runtime finished opening the profile.
    pub fn ready(&self) -> bool {
        self.ready
    }

    /// Bounds pending requests even if the child never returns its open response.
    pub fn deadline(&self) -> Option<Instant> {
        self.process
            .as_ref()
            .filter(|_| !self.ready)
            .map(|process| process.deadline)
    }

    /// Defers requests until the worker has reported whether it initialized the cache.
    pub fn forward(
        &mut self,
        frame: Value,
        open: impl FnOnce() -> Value,
        read_output: impl FnOnce(ChildStdout) -> io::Result<()>,
    ) -> io::Result<()> {
        let Some(launch) = self.launch.as_ref() else {
            let request = frame["params"]["type"]
                .as_str()
                .or_else(|| frame["method"].as_str())
                .unwrap_or("unknown");
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("Unsupported Rust backend request {request:?}."),
            ));
        };
        if self.ready {
            return self.send(&frame);
        }
        if self.pending.len() >= MAX_PENDING {
            return Err(io::Error::other(
                "The compatibility worker startup queue is full.",
            ));
        }
        if self.process.is_none() {
            self.process = Some(launch.start(open(), read_output)?);
        }
        self.pending.push(frame);
        Ok(())
    }

    /// Releases the requests waiting for startup so the daemon can route them again.
    pub fn finish_open(&mut self) -> Vec<Value> {
        self.ready = true;
        std::mem::take(&mut self.pending)
    }

    /// Writes a frame for an established worker connection.
    pub fn send(&mut self, frame: &Value) -> io::Result<()> {
        let process = self
            .process
            .as_mut()
            .ok_or_else(|| io::Error::other("The compatibility worker is not running."))?;
        write_line(&mut process.input, &frame.to_string())
    }

    /// Closes the private pipe, allowing the worker to dispose of its SQLite and Codex connections.
    pub fn stop(self) -> io::Result<()> {
        let Some(Process {
            mut child, input, ..
        }) = self.process
        else {
            return Ok(());
        };
        drop(input);
        let deadline = Instant::now() + SHUTDOWN_GRACE;
        loop {
            if let Some(status) = child.0.try_wait()? {
                if status.success() {
                    return Ok(());
                }
                return Err(io::Error::other(format!(
                    "Backend worker exited with {status}."
                )));
            }
            if Instant::now() >= deadline {
                child.terminate()?;
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "The backend worker did not shut down in time.",
                ));
            }
            thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Launch {
    /// Creates a private worker process and sends its initial profile snapshot.
    fn start(
        &self,
        open: Value,
        read_output: impl FnOnce(ChildStdout) -> io::Result<()>,
    ) -> io::Result<Process> {
        let mut command = Command::new(&self.executable);
        command
            .arg(&self.entrypoint)
            .env("ELECTRON_RUN_AS_NODE", "1")
            .env_remove("NODE_OPTIONS")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        hide_window(&mut command);
        let mut child = OwnedChild(command.spawn().map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("Unable to start the backend worker: {error}"),
            )
        })?);
        let mut input = child
            .0
            .stdin
            .take()
            .ok_or_else(|| io::Error::other("Missing worker input."))?;
        let output = child
            .0
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("Missing worker output."))?;
        write_line(&mut input, &open.to_string())?;
        read_output(output)?;
        Ok(Process {
            child,
            input,
            deadline: Instant::now() + STARTUP_GRACE,
        })
    }
}
