use std::ffi::OsString;
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::application_host::HostDialogs;
use crate::child_process::{OwnedChild, hide_window};
use crate::codex_session::write_line;
use crate::emoji_catalog::EmojiCatalog;
use crate::json_file::JsonFile;
use crate::project_tasks::{Operation, TaskError};
use crate::task_queue::TaskQueue;

const PROTOCOL_VERSION: u64 = 1;
const WORKER_SHUTDOWN_GRACE: Duration = Duration::from_secs(3);

#[derive(Clone, Copy)]
enum Endpoint {
    Desktop,
    Worker,
    Tasks,
}

struct Incoming {
    endpoint: Endpoint,
    message: io::Result<Option<Value>>,
}

/// Opens the private desktop protocol and owns the compatibility worker for this client.
pub(crate) fn serve(mut args: impl Iterator<Item = OsString>) -> io::Result<()> {
    let executable = args
        .next()
        .ok_or_else(|| invalid("Expected a worker runtime."))?;
    let entrypoint = args
        .next()
        .ok_or_else(|| invalid("Expected a worker entry point."))?;
    if args.next().is_some() {
        return Err(invalid("Unexpected desktop backend arguments."));
    }
    let (incoming, messages) = mpsc::sync_channel(16);
    spawn_reader(Endpoint::Desktop, incoming.clone(), || io::stdin().lock())?;
    let Some(mut open) = receive(&messages)?.message? else {
        return Ok(());
    };
    let mut desktop = io::stdout().lock();
    let id = request_id(&open)?;
    let session = match ApplicationSession::open(&mut open) {
        Ok(session) => session,
        Err(error) => {
            send(&mut desktop, &response(id, Err(&error.to_string())))?;
            return Err(error);
        }
    };
    let mut command = Command::new(executable);
    command
        .arg(entrypoint)
        .env("ELECTRON_RUN_AS_NODE", "1")
        .env_remove("NODE_OPTIONS")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    hide_window(&mut command);
    let mut worker = match command.spawn() {
        Ok(child) => OwnedChild(child),
        Err(error) => {
            send(
                &mut desktop,
                &response(
                    id,
                    Err(&format!("Unable to start the backend worker: {error}")),
                ),
            )?;
            return Err(error);
        }
    };
    let mut worker_input = worker
        .0
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("Missing worker input."))?;
    let worker_output = worker
        .0
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("Missing worker output."))?;
    spawn_reader(Endpoint::Worker, incoming.clone(), move || {
        BufReader::new(worker_output)
    })?;
    let (tasks, task_thread) =
        TaskQueue::start(session.cache_path.clone(), move |id, request, result| {
            incoming
                .send(Incoming {
                    endpoint: Endpoint::Tasks,
                    message: Ok(Some(task_result(id, request, result))),
                })
                .is_ok()
        })?;
    send(&mut worker_input, &open)?;
    let routed = session.route(&messages, &mut desktop, &mut worker_input, &tasks);
    drop(tasks);
    drop(messages);
    drop(worker_input);
    let stopped = stop_worker(&mut worker);
    let tasks_stopped = task_thread
        .join()
        .map_err(|_| io::Error::other("The project task queue failed."));
    routed.and(stopped).and(tasks_stopped)
}

/// Owns data paths selected during the trusted desktop handshake.
struct ApplicationSession {
    open_id: u64,
    settings: JsonFile,
    current_settings: Option<Value>,
    cache_path: PathBuf,
    cache_available: bool,
    emoji_catalog: EmojiCatalog,
    dialogs: HostDialogs,
}

impl ApplicationSession {
    /// Restores old settings before opening the application's current backend.
    fn open(frame: &mut Value) -> io::Result<Self> {
        if frame["kind"] != "request"
            || frame["method"] != "open"
            || frame["params"]["protocolVersion"].as_u64() != Some(PROTOCOL_VERSION)
        {
            return Err(invalid(
                "Expected a compatible desktop backend open request.",
            ));
        }
        let directory = frame["params"]["userDataPath"]
            .as_str()
            .map(Path::new)
            .filter(|path| path.is_absolute())
            .ok_or_else(|| invalid("Expected an absolute application data path."))?;
        let session = Self {
            open_id: request_id(frame)?,
            settings: JsonFile::new(directory, "settings.json"),
            current_settings: None,
            cache_path: directory
                .join("opencodex-cache")
                .join("opencodex-cache.sqlite"),
            cache_available: false,
            emoji_catalog: EmojiCatalog::new(directory),
            dialogs: HostDialogs::new(),
        };
        frame["params"]["rawSettings"] = session.settings.read().unwrap_or_default();
        frame["params"]["daemonPath"] = json!(std::env::current_exe()?);
        Ok(session)
    }

    /// Routes both directions so the worker can ask the desktop for native UI effects.
    fn route(
        mut self,
        messages: &Receiver<Incoming>,
        mut desktop: impl Write,
        mut worker: impl Write,
        tasks: &TaskQueue,
    ) -> io::Result<()> {
        loop {
            let incoming = receive(messages)?;
            let Some(frame) = incoming.message? else {
                return match incoming.endpoint {
                    Endpoint::Desktop => Ok(()),
                    Endpoint::Worker => Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "The backend worker disconnected.",
                    )),
                    Endpoint::Tasks => Err(invalid("The project task queue disconnected.")),
                };
            };
            match incoming.endpoint {
                Endpoint::Desktop => self.route_desktop(frame, &mut desktop, &mut worker, tasks)?,
                Endpoint::Worker => self.route_worker(frame, &mut desktop, &mut worker)?,
                Endpoint::Tasks => send_task_result(&mut desktop, &mut worker, &frame)?,
            }
        }
    }

    /// Services native application calls and forwards remaining UI requests.
    fn route_desktop(
        &mut self,
        mut frame: Value,
        desktop: impl Write,
        worker: impl Write,
        tasks: &TaskQueue,
    ) -> io::Result<()> {
        let id = request_id(&frame)?;
        if frame["kind"] == "response" {
            if HostDialogs::owns(id) {
                if let Some(reply) = self.dialogs.complete(id, frame) {
                    return send(desktop, &reply);
                }
                return Ok(());
            }
            return send(worker, &frame);
        }
        if frame["kind"] != "request" {
            return Err(invalid("Expected a desktop request or host reply."));
        }
        match frame["method"].as_str() {
            Some("request") => match frame["params"]["type"].as_str() {
                Some("settings.get") => {
                    let settings = self
                        .current_settings
                        .clone()
                        .ok_or("The application backend is not open.");
                    send(desktop, &response(id, settings.map(Some)))
                }
                Some("emojiCatalog.get") => {
                    send(desktop, &response(id, Ok(Some(self.emoji_catalog.read()))))
                }
                Some("emojiCatalog.update") => reply_to_io(
                    desktop,
                    id,
                    self.emoji_catalog
                        .update(&frame["params"]["overrides"])
                        .map(Some),
                ),
                Some(request) => {
                    if let Some(operation) = Operation::for_request(request) {
                        if !self.cache_available {
                            let result =
                                task_result(id, frame["params"].take(), operation.without_cache());
                            return send_task_result(desktop, worker, &result);
                        }
                        return match tasks.submit(id, operation, frame["params"].take()) {
                            Ok(()) => Ok(()),
                            Err(message) => send(desktop, &response(id, Err(message))),
                        };
                    }
                    match self.dialogs.open(id, request) {
                        Ok(Some(dialog)) => send(desktop, &dialog),
                        Ok(None) => send(worker, &frame),
                        Err(message) => send(desktop, &response(id, Err(message))),
                    }
                }
                None => send(
                    desktop,
                    &response(id, Err("Expected an OpenCodexUI request type.")),
                ),
            },
            Some(
                "activity"
                | "renderer.reset"
                | "error.report"
                | "dictation.transcribe"
                | "dictation.cancel",
            ) => send(worker, &frame),
            _ => send(
                desktop,
                &response(id, Err("Unknown desktop backend method.")),
            ),
        }
    }

    /// Owns persistence while allowing approved native callbacks and backend notifications.
    fn route_worker(
        &mut self,
        mut frame: Value,
        desktop: impl Write,
        worker: impl Write,
    ) -> io::Result<()> {
        match frame["kind"].as_str() {
            Some("response") => {
                if frame["id"].as_u64() == Some(self.open_id) && frame["ok"] == true {
                    let settings = self.accept_worker_open(frame["result"].take());
                    frame["result"] = settings;
                }
                send(desktop, &frame)
            }
            Some("notice") => send(desktop, &frame),
            Some("request") => {
                let id = request_id(&frame)?;
                match frame["method"].as_str() {
                    Some("host.request") if !HostDialogs::owns(id) => send(desktop, &frame),
                    Some("settings.save") if frame["params"].is_object() => {
                        let next_settings = &frame["params"];
                        let saved = self.settings.write(next_settings).map(|()| {
                            self.current_settings = Some(next_settings.clone());
                            None
                        });
                        reply_to_io(worker, id, saved)
                    }
                    _ => send(
                        worker,
                        &response(id, Err("Unknown backend worker request.")),
                    ),
                }
            }
            _ => Err(invalid("Expected a backend worker message.")),
        }
    }

    /// Keeps the public open response unchanged while recording successful cache startup.
    fn accept_worker_open(&mut self, mut result: Value) -> Value {
        self.cache_available = result["cacheAvailable"].as_bool() == Some(true);
        let settings = result
            .get_mut("settings")
            .map(Value::take)
            .unwrap_or_default();
        self.current_settings = Some(settings.clone());
        settings
    }
}

/// Keeps task errors in the existing application log and error event stream.
fn task_result(id: u64, request: Value, result: Result<Value, TaskError>) -> Value {
    match result {
        Ok(value) => response(id, Ok(Some(value))),
        Err(error) => json!({
            "kind": "request", "id": id, "method": "error.report",
            "params": { "request": request, "message": error.to_string() },
        }),
    }
}

/// The diagnostics handler returns its error under the original request ID.
fn send_task_result(desktop: impl Write, worker: impl Write, frame: &Value) -> io::Result<()> {
    if frame["kind"] == "response" {
        return send(desktop, frame);
    }
    send(worker, frame)
}

/// Delivers an individual pipe's input in order while the other side may also send frames.
fn spawn_reader<R: BufRead>(
    endpoint: Endpoint,
    sender: SyncSender<Incoming>,
    open: impl FnOnce() -> R + Send + 'static,
) -> io::Result<()> {
    thread::Builder::new().spawn(move || {
        let mut input = open();
        let mut line = String::new();
        loop {
            line.clear();
            let message = input.read_line(&mut line).and_then(|count| {
                if count == 0 {
                    return Ok(None);
                }
                serde_json::from_str(&line)
                    .map(Some)
                    .map_err(io::Error::other)
            });
            let finished = !matches!(message, Ok(Some(_)));
            if sender.send(Incoming { endpoint, message }).is_err() || finished {
                break;
            }
        }
    })?;
    Ok(())
}

/// Reports a connection closing independently from the contents of its last frame.
fn receive(messages: &Receiver<Incoming>) -> io::Result<Incoming> {
    messages
        .recv()
        .map_err(|_| invalid("Desktop backend pipes closed."))
}

/// Encodes a reply without a result field when the desktop operation returns void.
fn response(id: u64, reply: Result<Option<Value>, &str>) -> Value {
    match reply {
        Ok(Some(value)) => json!({ "kind": "response", "id": id, "ok": true, "result": value }),
        Ok(None) => json!({ "kind": "response", "id": id, "ok": true }),
        Err(message) => json!({ "kind": "response", "id": id, "ok": false, "message": message }),
    }
}

/// Returns storage failures to the origin without tearing down still-valid requests.
fn reply_to_io(writer: impl Write, id: u64, result: io::Result<Option<Value>>) -> io::Result<()> {
    match result {
        Ok(value) => send(writer, &response(id, Ok(value))),
        Err(error) => send(writer, &response(id, Err(&error.to_string()))),
    }
}

/// Reads the correlation ID supplied by a side of the private connection.
fn request_id(frame: &Value) -> io::Result<u64> {
    frame["id"]
        .as_u64()
        .ok_or_else(|| invalid("Expected a desktop backend request ID."))
}

/// Writes and flushes a complete frame.
fn send(output: impl Write, frame: &Value) -> io::Result<()> {
    write_line(output, &frame.to_string())
}

/// Describes an invalid startup or wire message.
fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

/// Gives the worker time to close SQLite and source sessions before force termination.
fn stop_worker(worker: &mut OwnedChild) -> io::Result<()> {
    let deadline = Instant::now() + WORKER_SHUTDOWN_GRACE;
    loop {
        if let Some(status) = worker.0.try_wait()? {
            return if status.success() {
                Ok(())
            } else {
                Err(io::Error::other(format!(
                    "Backend worker exited with {status}."
                )))
            };
        }
        if Instant::now() >= deadline {
            worker.terminate()?;
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "The backend worker did not shut down in time.",
            ));
        }
        thread::sleep(Duration::from_millis(20));
    }
}
