use std::io;
use std::process::{Child, Command, ExitStatus};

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
