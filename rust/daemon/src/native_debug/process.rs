use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;
use uuid::Uuid;

use crate::child_process::{self, OwnedChild};

const STARTUP_TIMEOUT: Duration = Duration::from_secs(10);
const DIAGNOSTIC_LIMIT: usize = 8192;

/// Owns the launched adapter process and its descendants, independently from attached programs.
pub(super) struct AdapterProcess {
    child: OwnedChild,
    #[cfg(windows)]
    _job: crate::source_resources::windows::Job,
    diagnostics: Arc<Mutex<Vec<u8>>>,
}

impl AdapterProcess {
    /// Starts the bundled standalone server on an ephemeral loopback port.
    pub fn spawn(options: &Value) -> io::Result<(Self, Receiver<u16>)> {
        let entry = options["debugAdapterPath"]
            .as_str()
            .filter(|entry| !entry.is_empty())
            .ok_or_else(|| io::Error::other("The bundled debugger adapter is unavailable."))?;
        if !Path::new(entry).is_file() {
            return Err(io::Error::other(
                "The bundled debugger adapter is unavailable.",
            ));
        }
        let executable = options["debugAdapterExecutable"]
            .as_str()
            .filter(|value| !value.is_empty())
            .unwrap_or("node");
        let mut command = Command::new(executable);
        command
            .args([entry, "0", "127.0.0.1"])
            .env_remove("NODE_OPTIONS");
        if options["debugAdapterElectron"] == true {
            command.env("ELECTRON_RUN_AS_NODE", "1");
        } else {
            command.env_remove("ELECTRON_RUN_AS_NODE");
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        #[cfg(windows)]
        let job = crate::source_resources::windows::Job::for_tool()?;
        let mut child = child_process::spawn_captured(&mut command, Stdio::null())?;
        #[cfg(windows)]
        job.assign(&child.0)?;
        let stdout = child
            .0
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("Missing debugger output pipe."))?;
        let stderr = child
            .0
            .stderr
            .take()
            .ok_or_else(|| io::Error::other("Missing debugger diagnostic pipe."))?;
        let diagnostics = Arc::new(Mutex::new(Vec::new()));
        let (port, ready) = mpsc::channel();
        drain(stdout, diagnostics.clone(), Some(port))?;
        drain(stderr, diagnostics.clone(), None)?;
        Ok((
            Self {
                child,
                #[cfg(windows)]
                _job: job,
                diagnostics,
            },
            ready,
        ))
    }

    /// Bounds startup independently from any pending user action and stops promptly on cancellation.
    pub fn wait_port(
        &mut self,
        ready: Receiver<u16>,
        stopping: impl Fn() -> bool,
    ) -> io::Result<u16> {
        let deadline = Instant::now() + STARTUP_TIMEOUT;
        while !stopping() {
            self.check_active()?;
            match ready.recv_timeout(Duration::from_millis(40)) {
                Ok(port) => return Ok(port),
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(self.error("Debugger adapter closed its output."));
                }
                Err(RecvTimeoutError::Timeout) if Instant::now() >= deadline => {
                    return Err(self.error("Debugger adapter startup timed out."));
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
        Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "Debug launch cancelled.",
        ))
    }

    /// Gives normal session updates the adapter's last bounded diagnostics when it exits unexpectedly.
    pub fn check_active(&mut self) -> io::Result<()> {
        if let Some(status) = self.child.0.try_wait()? {
            return Err(self.error(&format!("Debugger adapter exited ({status}).")));
        }
        Ok(())
    }

    /// Appends process diagnostics without retaining unbounded standard streams.
    fn error(&self, message: &str) -> io::Error {
        let tail = self.diagnostics.lock().unwrap();
        let output = String::from_utf8_lossy(&tail);
        io::Error::other(format!("{message} {}", output.trim()).trim_end().to_owned())
    }
}

impl Drop for AdapterProcess {
    fn drop(&mut self) {
        #[cfg(unix)]
        if matches!(self.child.0.try_wait(), Ok(None)) {
            // This process created the group before launching the adapter. Attached targets keep their own group.
            unsafe {
                libc::kill(-(self.child.0.id() as i32), libc::SIGKILL);
            }
        }
    }
}

/// Keeps the tail of each stream and finds the startup address even across fragmented reads.
fn drain(
    mut pipe: impl Read + Send + 'static,
    diagnostics: Arc<Mutex<Vec<u8>>>,
    mut ready: Option<Sender<u16>>,
) -> io::Result<()> {
    thread::Builder::new()
        .name("debugger-adapter-output".into())
        .spawn(move || {
            let mut buffer = [0; 4096];
            let mut stdout = Vec::new();
            while let Ok(size) = pipe.read(&mut buffer) {
                if size == 0 {
                    break;
                }
                record(&mut diagnostics.lock().unwrap(), &buffer[..size]);
                if let Some(sender) = ready.as_ref() {
                    record(&mut stdout, &buffer[..size]);
                    let stdout = String::from_utf8_lossy(&stdout);
                    if let Some(port) = stdout
                        .split_inclusive('\n')
                        .filter(|line| line.ends_with('\n'))
                        .find_map(listening_port)
                    {
                        let _ = sender.send(port);
                        ready = None;
                    }
                }
            }
        })?;
    Ok(())
}

/// Recognizes the standalone adapter's explicit loopback announcement.
fn listening_port(line: &str) -> Option<u16> {
    let (_, address) = line.split_once("Debug server listening at ")?;
    let (host, port) = address.trim().rsplit_once(':')?;
    if !matches!(host, "127.0.0.1" | "http://127.0.0.1") {
        return None;
    }
    port.parse::<u16>().ok().filter(|port| *port > 0)
}

/// Retains only the last eight KiB of a stream.
fn record(tail: &mut Vec<u8>, bytes: &[u8]) {
    tail.extend_from_slice(bytes);
    if tail.len() > DIAGNOSTIC_LIMIT {
        tail.drain(..tail.len() - DIAGNOSTIC_LIMIT);
    }
}

/// Owns the fresh user-data directory supplied to a launched Chrome instance.
pub(super) struct BrowserProfile {
    root: PathBuf,
    path: PathBuf,
}

impl BrowserProfile {
    /// Reserves a fresh managed child of the host's temporary directory.
    pub fn new() -> io::Result<Self> {
        let root = std::path::absolute(std::env::temp_dir())?;
        let path = root.join(format!("opencodex-debug-{}", Uuid::new_v4()));
        fs::create_dir(&path)?;
        Ok(Self { root, path })
    }

    /// Supplies the owned profile only to the launched browser.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for BrowserProfile {
    fn drop(&mut self) {
        if self.path.parent() == Some(self.root.as_path())
            && fs::symlink_metadata(&self.path)
                .is_ok_and(|entry| entry.is_dir() && !crate::native_git_worktrees::is_link(&entry))
        {
            for attempt in 0..4 {
                match fs::remove_dir_all(&self.path) {
                    Ok(()) => return,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => return,
                    Err(_) if attempt < 3 => thread::sleep(Duration::from_millis(40)),
                    Err(error) => eprintln!("Unable to remove debugger browser profile: {error}"),
                }
            }
        }
    }
}
