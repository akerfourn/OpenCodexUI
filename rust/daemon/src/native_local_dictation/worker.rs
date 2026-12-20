use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::{inference::Whisper, model};
use crate::application_wire::invalid;
use crate::child_process::{OwnedChild, hide_window};

const INPUT_LIMIT: u64 = 6 * 1024 * 1024;
const OUTPUT_LIMIT: u64 = 512 * 1024;
const WAIT_STEP: Duration = Duration::from_millis(20);
const TIMEOUT: Duration = Duration::from_secs(15 * 60);

#[derive(Deserialize, Serialize)]
pub(super) struct Request {
    pub directory: PathBuf,
    pub library: PathBuf,
    pub operation: Operation,
}

#[derive(Deserialize, Serialize)]
pub(super) enum Operation {
    Install { model: String },
    Transcribe { audio: String, language: String },
}

#[derive(Deserialize, Serialize)]
enum Reply {
    Progress(u8),
    Done(String),
    Failed(String),
}

/// Runs a single CPU or download job in this daemon's isolated child mode.
pub(crate) fn serve() -> io::Result<()> {
    let mut input = BufReader::new(io::stdin());
    let request =
        read_frame(&mut input, INPUT_LIMIT)?.ok_or_else(|| invalid("Expected a dictation job."))?;
    thread::Builder::new()
        .name("dictation-owner".into())
        .spawn(move || {
            // The parent holds the pipe open until this process has exited.
            let _ = input.read(&mut [0]);
            std::process::exit(1);
        })?;
    let mut output = io::stdout().lock();
    let result = execute(request, |percent| {
        send_frame(&mut output, &Reply::Progress(percent))
    });
    let reply = match result {
        Ok(text) => Reply::Done(text),
        Err(error) => Reply::Failed(error.to_string()),
    };
    send_frame(&mut output, &reply)
}

/// Performs one isolated operation without touching conversations or sending audio to the network.
fn execute(request: Request, progress: impl FnMut(u8) -> io::Result<()>) -> io::Result<String> {
    if !request.directory.is_absolute() || !request.library.is_absolute() {
        return Err(invalid(
            "Expected absolute model and inference runtime paths.",
        ));
    }
    match request.operation {
        Operation::Install { model: id } => {
            model::download(&id, &request.directory, progress)?;
            model::check_files(&request.directory)?;
            Whisper::load(&request.directory, &request.library)?;
            Ok(String::new())
        }
        Operation::Transcribe { audio, language } => {
            let pcm = crate::native_codex_dictation::decode_audio(&audio)?;
            drop(audio);
            model::check_files(&request.directory)?;
            Whisper::load(&request.directory, &request.library)?.transcribe(&pcm, &language)
        }
    }
}

/// Keeps audio on a private pipe and releases model files before returning or acknowledging cancellation.
pub(super) fn run(
    request: Request,
    cancelled: impl Fn() -> bool,
    mut progress: impl FnMut(u8),
) -> io::Result<String> {
    let deadline = Instant::now() + TIMEOUT;
    check_wait(deadline, &cancelled)?;
    let mut command = Command::new(std::env::current_exe()?);
    command
        .arg("--dictation-worker")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    hide_window(&mut command);
    let mut child = OwnedChild(command.spawn()?);
    let mut input = child.0.stdin.take().ok_or_else(disconnected)?;
    let stdout = child.0.stdout.take().ok_or_else(disconnected)?;
    let writer = thread::Builder::new()
        .name("dictation-write".into())
        .spawn(move || send_frame(&mut input, &request).map(|()| input))?;
    let (send, receive) = mpsc::sync_channel(4);
    let reader = thread::Builder::new()
        .name("dictation-read".into())
        .spawn(move || {
            let mut output = BufReader::new(stdout);
            loop {
                let frame = read_frame(&mut output, OUTPUT_LIMIT);
                let more = matches!(frame, Ok(Some(Reply::Progress(_))));
                if send.send(frame).is_err() || !more {
                    break;
                }
            }
        })?;

    let result = loop {
        if let Err(error) = check_wait(deadline, &cancelled) {
            break Err(error);
        }
        match receive.recv_timeout(WAIT_STEP) {
            Ok(Ok(Some(Reply::Progress(percent)))) => progress(percent),
            Ok(Ok(Some(Reply::Done(text)))) => break Ok(text),
            Ok(Ok(Some(Reply::Failed(message)))) => break Err(io::Error::other(message)),
            Ok(Err(error)) => break Err(error),
            Ok(Ok(None)) | Err(RecvTimeoutError::Disconnected) => break Err(disconnected()),
            Err(RecvTimeoutError::Timeout) => continue,
        }
    };
    drop(receive);
    let result = result.and_then(|text| {
        loop {
            check_wait(deadline, &cancelled)?;
            if let Some(status) = child.0.try_wait()? {
                return if status.success() {
                    Ok(text)
                } else {
                    Err(disconnected())
                };
            }
            thread::sleep(WAIT_STEP);
        }
    });
    let reaped = child.terminate();
    let _ = writer.join();
    let _ = reader.join();
    reaped?;
    result
}

/// Reads one bounded worker frame without allowing unexpected output to expand memory use.
fn read_frame<T: serde::de::DeserializeOwned>(
    input: &mut impl BufRead,
    limit: u64,
) -> io::Result<Option<T>> {
    let mut frame = Vec::new();
    let count = input.take(limit + 1).read_until(b'\n', &mut frame)?;
    if count == 0 {
        return Ok(None);
    }
    if count as u64 > limit || frame.last() != Some(&b'\n') {
        return Err(invalid("Invalid dictation worker frame."));
    }
    Ok(Some(
        serde_json::from_slice(&frame).map_err(|_| invalid("Invalid dictation worker frame."))?,
    ))
}

/// Flushes one whole JSON frame without including its contents in errors.
fn send_frame(mut output: impl Write, value: &impl Serialize) -> io::Result<()> {
    serde_json::to_writer(&mut output, value).map_err(io::Error::other)?;
    output.write_all(b"\n")?;
    output.flush()
}

/// Separates cancellation, timeout, and child failure for the renderer.
fn check_wait(deadline: Instant, cancelled: impl Fn() -> bool) -> io::Result<()> {
    if cancelled() {
        return Err(super::cancelled());
    }
    if Instant::now() >= deadline {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "Dictation operation timed out.",
        ));
    }
    Ok(())
}

/// Reports an unexpected close without emitting private audio or runtime diagnostics.
fn disconnected() -> io::Error {
    io::Error::other("The local dictation worker stopped unexpectedly.")
}
