use std::io;
use std::process::{Child, ChildStdin, Command, ExitStatus};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::thread;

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
