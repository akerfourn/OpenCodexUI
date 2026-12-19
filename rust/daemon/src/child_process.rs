use std::io::{self, Read};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::thread;
use std::time::{Duration, Instant};

use crate::codex_session::write_line;

/// Reaps a child if setting up its pipes or forwarding messages fails.
pub(crate) struct OwnedChild(pub Child);

impl OwnedChild {
    /// Terminates this child and waits for its resources to be released.
    pub fn terminate(&mut self) -> io::Result<ExitStatus> {
        if let Some(status) = self.0.try_wait()? {
            return Ok(status);
        }
        self.0.kill()?;
        self.0.wait()
    }
}

impl Drop for OwnedChild {
    fn drop(&mut self) {
        if let Err(error) = self.terminate() {
            eprintln!("Unable to reap an owned daemon child: {error}");
        }
    }
}

/// Keeps console programs hidden when the desktop app launches them on Windows.
pub(crate) fn hide_window(_command: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        _command.creation_flags(CREATE_NO_WINDOW);
    }
}

/// One bounded host subprocess result.
pub(crate) struct Captured {
    pub status: ExitStatus,
    pub stdout: CapturedStream,
    pub stderr: CapturedStream,
}

/// A pipe's bounded contents and whether any later bytes were discarded.
pub(crate) struct CapturedStream {
    pub bytes: Vec<u8>,
    pub truncated: bool,
}

/// Runs a host tool without requiring a Codex session or allowing pipe backpressure to stall it.
pub(crate) fn capture(mut command: Command, timeout: Duration, cap: usize) -> io::Result<Captured> {
    let child = spawn_captured(&mut command, Stdio::null())?;
    capture_child(child, timeout, cap, || false, OwnedChild::terminate)
}

/// Spawns a hidden host tool with pipes owned by its caller.
pub(crate) fn spawn_captured(command: &mut Command, input: Stdio) -> io::Result<OwnedChild> {
    command
        .stdin(input)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    hide_window(command);
    command.spawn().map(OwnedChild)
}

/// Stops a bounded process when its owner shuts down, including while its output is draining.
pub(crate) fn capture_child(
    mut child: OwnedChild,
    timeout: Duration,
    cap: usize,
    cancelled: impl Fn() -> bool,
    terminate: impl FnOnce(&mut OwnedChild) -> io::Result<ExitStatus>,
) -> io::Result<Captured> {
    let Some(stdout) = child.0.stdout.take() else {
        return Err(io::Error::other("Missing tool output pipe."));
    };
    let Some(stderr) = child.0.stderr.take() else {
        return Err(io::Error::other("Missing tool diagnostic pipe."));
    };
    let stdout = drain(stdout, cap)?;
    let stderr = drain(stderr, cap)?;
    let deadline = Instant::now() + timeout;
    let status = loop {
        if cancelled() {
            terminate(&mut child)?;
            return Err(interrupted());
        }
        if let Some(status) = child.0.try_wait()? {
            break status;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            terminate(&mut child)?;
            return Err(timed_out());
        }
        thread::sleep(remaining.min(Duration::from_millis(15)));
    };
    let receive = |pipe: mpsc::Receiver<io::Result<CapturedStream>>| loop {
        if cancelled() {
            return Err(interrupted());
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        match pipe.recv_timeout(remaining.min(Duration::from_millis(25))) {
            Ok(result) => return result,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(io::Error::other("The tool output pipe closed prematurely."));
            }
            Err(mpsc::RecvTimeoutError::Timeout) if remaining.is_zero() => return Err(timed_out()),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    };
    Ok(Captured {
        status,
        stdout: receive(stdout)?,
        stderr: receive(stderr)?,
    })
}

/// Describes cancellation independently from a process error or timeout.
fn interrupted() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "The application is closing.")
}

/// Drains a pipe to completion, retaining only the configured byte prefix.
fn drain(
    mut pipe: impl Read + Send + 'static,
    cap: usize,
) -> io::Result<mpsc::Receiver<io::Result<CapturedStream>>> {
    let (send, receive) = mpsc::channel();
    thread::Builder::new()
        .name("native-tool-output".into())
        .spawn(move || {
            let mut read = || -> io::Result<CapturedStream> {
                let mut capture = CapturedStream {
                    bytes: Vec::new(),
                    truncated: false,
                };
                let mut buffer = [0; 8192];
                loop {
                    let count = pipe.read(&mut buffer)?;
                    if count == 0 {
                        return Ok(capture);
                    }
                    let retained = count.min(cap.saturating_sub(capture.bytes.len()));
                    capture.bytes.extend_from_slice(&buffer[..retained]);
                    capture.truncated |= retained < count;
                }
            };
            let _ = send.send(read());
        })?;
    Ok(receive)
}

/// Reports an owned tool timeout independently from its command or output.
fn timed_out() -> io::Error {
    io::Error::new(
        io::ErrorKind::TimedOut,
        "The native tool did not finish in time.",
    )
}

/// Keeps a child's blocking stdin separate from the application protocol loop.
pub(crate) struct ProcessInput(SyncSender<(u64, String)>);

impl ProcessInput {
    /// Writes each frame in order and lets the owner observe delivery or pipe failure.
    pub fn spawn(
        mut input: ChildStdin,
        capacity: usize,
        mut written: impl FnMut(u64, io::Result<()>) -> bool + Send + 'static,
    ) -> io::Result<Self> {
        let (writer, pending) = mpsc::sync_channel::<(u64, String)>(capacity);
        thread::Builder::new()
            .name("codex-input-writer".into())
            .spawn(move || {
                while let Ok((id, frame)) = pending.recv() {
                    if !written(id, write_line(&mut input, &frame)) {
                        break;
                    }
                }
            })?;
        Ok(Self(writer))
    }

    /// Binds backpressure to this source while the daemon continues servicing other calls.
    pub fn submit(&self, id: u64, frame: String) -> io::Result<()> {
        self.0.try_send((id, frame)).map_err(|error| match error {
            TrySendError::Full(_) => io::Error::other("The Codex source write queue is full."),
            TrySendError::Disconnected(_) => {
                io::Error::new(io::ErrorKind::BrokenPipe, "The Codex source input closed.")
            }
        })
    }
}
