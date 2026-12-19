use std::io;
use std::process::{Command, Stdio};
use std::time::Duration;

use crate::child_process::{Captured, OwnedChild, capture_child, spawn_captured};
use crate::source_launch::Launch;

const OUTPUT_LIMIT: usize = 256 * 1024;

/// Runs the existing Codex CLI updater with bounded output and an owned process tree.
pub(super) fn run(
    launcher: Launch,
    timeout: Duration,
    cancelled: impl Fn() -> bool,
) -> io::Result<Captured> {
    if cancelled() {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "The application is closing.",
        ));
    }
    #[cfg(windows)]
    {
        use std::io::Write;

        let job = crate::source_resources::windows::Job::for_tool()?;
        let mut gate = Command::new(std::env::current_exe()?);
        gate.arg("--run-codex-updater")
            .arg(launcher.executable)
            .args(launcher.args);
        let mut child = spawn_captured(&mut gate, Stdio::piped())?;
        job.assign(&child.0)?;
        let mut input = child
            .0
            .stdin
            .take()
            .ok_or_else(|| io::Error::other("Missing updater gate."))?;
        input.write_all(&[1])?;
        drop(input);
        capture_child(
            child,
            timeout,
            OUTPUT_LIMIT,
            cancelled,
            OwnedChild::terminate,
        )
    }
    #[cfg(not(windows))]
    {
        let mut command = Command::new(launcher.executable);
        command.args(launcher.args);
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        let child = spawn_captured(&mut command, Stdio::null())?;
        capture_child(child, timeout, OUTPUT_LIMIT, cancelled, terminate)
    }
}

/// Waits for Job Object assignment before starting the updater anywhere in the process tree.
#[cfg(windows)]
pub(crate) fn run_gated_updater(
    mut args: impl Iterator<Item = std::ffi::OsString>,
) -> io::Result<()> {
    use std::io::Read;

    let executable = args
        .next()
        .ok_or_else(|| io::Error::other("Missing Codex update executable."))?;
    let mut ready = [0];
    io::stdin().lock().read_exact(&mut ready)?;
    if ready != [1] {
        return Err(io::Error::other("Invalid updater gate."));
    }
    let mut command = Command::new(executable);
    command.args(args).stdin(Stdio::null());
    crate::child_process::hide_window(&mut command);
    let status = command.status()?;
    if !status.success() {
        std::process::exit(status.code().unwrap_or(1));
    }
    Ok(())
}

/// Terminates the private process group while its leader still owns the child ID.
#[cfg(not(windows))]
fn terminate(child: &mut OwnedChild) -> io::Result<std::process::ExitStatus> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if let Some(status) = child.0.try_wait()? {
        return Ok(status);
    } else if let Ok(group) = i32::try_from(child.0.id()) {
        // SAFETY: The updater is the group leader and its direct child PID has not been reaped.
        unsafe { libc::kill(-group, libc::SIGKILL) };
    }
    child.terminate()
}
