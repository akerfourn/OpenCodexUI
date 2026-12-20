mod breakpoints;
mod execution;
mod handshake;

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use uuid::Uuid;

use crate::application_wire::invalid;

use super::browser;
use super::configuration::{Configuration, Request, Target, port};
use super::dap::Connection;
use super::preferences::same_context;
use super::process::{AdapterProcess, BrowserProfile};

const POLL: Duration = Duration::from_millis(40);
const DISCONNECT_TIMEOUT: Duration = Duration::from_millis(1800);
const TARGET_TIMEOUT: Duration = Duration::from_secs(25);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Channel {
    Root = 0,
    Target = 1,
}

/// Owns the logical debug session and its separately initialized root and execution channels.
pub(super) struct Session {
    state: Mutex<State>,
    changed: Condvar,
    applying_breakpoints: Mutex<()>,
    publish: Box<dyn Fn() + Send + Sync>,
}

struct State {
    snapshot: Value,
    channels: [Option<Arc<Connection>>; 2],
    initialized: [bool; 2],
    target_reserved: bool,
    target_worker: Option<JoinHandle<()>>,
    target_ready: bool,
    startup_returned: bool,
    breakpoints: Vec<Value>,
    configured_paths: BTreeSet<String>,
    early_breakpoints: Option<BTreeMap<u64, Value>>,
    output_sequence: u64,
    output_due: Option<Instant>,
}

impl Session {
    /// Reserves the application slot before source access or process launch.
    pub fn new(
        configuration: Value,
        breakpoints: Vec<Value>,
        publish: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        Self {
            state: Mutex::new(State {
                snapshot: json!({"id":Uuid::new_v4().to_string(),"configuration":configuration,"state":"preparing",
                    "epoch":0,"capabilities":{},"breakpoints":[],"output":[]}),
                channels: [None, None],
                initialized: [false, false],
                target_reserved: false,
                target_worker: None,
                target_ready: false,
                startup_returned: false,
                breakpoints,
                configured_paths: BTreeSet::new(),
                early_breakpoints: None,
                output_sequence: 0,
                output_due: None,
            }),
            changed: Condvar::new(),
            applying_breakpoints: Mutex::new(()),
            publish: Box::new(publish),
        }
    }

    /// Returns only the public snapshot and no process handles or pending commands.
    pub fn snapshot(&self) -> Value {
        self.state.lock().unwrap().snapshot.clone()
    }

    /// Reports whether the session still owns a target or is tearing it down.
    pub fn active(&self) -> bool {
        self.state.lock().unwrap().active()
    }

    /// Reports whether debugging owns the specified source and an affected workspace path.
    pub fn uses_path(&self, source: &str, paths: &[&str]) -> bool {
        let state = self.state.lock().unwrap();
        let selected = &state.snapshot["configuration"]["context"];
        state.active()
            && selected["sourceId"] == source
            && selected["workspacePath"].as_str().is_some_and(|workspace| {
                paths.iter().any(|path| {
                    crate::source_paths::SourcePaths::Host
                        .contains(path, workspace)
                        .unwrap_or(false)
                })
            })
    }

    /// Resumes command processing once launch has acknowledged or failed and resources are released.
    pub fn wait_start(&self) {
        let state = self.state.lock().unwrap();
        drop(
            self.changed
                .wait_while(state, |state| !state.startup_returned && state.active())
                .unwrap(),
        );
    }

    /// Requests cleanup and wakes a thread waiting for either DAP channel to initialize.
    pub fn stop(&self, error: Option<String>) {
        let mut state = self.state.lock().unwrap();
        if !state.live() {
            return;
        }
        state.snapshot["state"] = json!("stopping");
        state.increment_epoch();
        state.snapshot.as_object_mut().unwrap().remove("threadId");
        if let Some(error) = error {
            state.snapshot["error"] = json!(error);
        }
        drop(state);
        self.changed.notify_all();
        (self.publish)();
    }

    /// Waits for the supervisor to release sockets and the owned process.
    pub fn wait_stop(&self) {
        let state = self.state.lock().unwrap();
        drop(
            self.changed
                .wait_while(state, |state| state.active())
                .unwrap(),
        );
    }

    /// Releases the session after thread creation fails before a supervisor could own it.
    pub fn fail_before_launch(&self, error: io::Error) {
        self.stop(Some(error.to_string()));
        self.ended();
    }

    /// Runs one app-owned session until exit, explicit stop, or application shutdown.
    pub fn supervise(
        self: Arc<Self>,
        options: Value,
        authorize: impl FnOnce(&Value) -> io::Result<()>,
    ) {
        let configuration = self.state.lock().unwrap().snapshot["configuration"].clone();
        let mut process = None;
        let mut profile = None;
        let result = (|| {
            authorize(&configuration["context"])?;
            let config = Configuration::parse(&configuration)?;
            self.start(&options, &config, &mut process, &mut profile)?;
            let process = process
                .as_mut()
                .expect("running session owns the adapter process");
            self.monitor(process)
        })();
        if let Err(error) = result {
            self.stop(Some(error.to_string()));
        } else {
            self.stop(None);
        }
        self.disconnect(configuration["request"] == "launch");
        drop(process);
        drop(profile);
        self.ended();
    }

    /// Launches the standalone adapter only after validating the exact local workspace.
    fn start(
        self: &Arc<Self>,
        options: &Value,
        config: &Configuration<'_>,
        process: &mut Option<AdapterProcess>,
        profile: &mut Option<BrowserProfile>,
    ) -> io::Result<()> {
        self.change(|state| {
            if state.live() {
                state.snapshot["state"] = json!("connecting");
            }
        });
        self.ensure_live()?;
        if config.target == Target::Chrome && config.request == Request::Attach {
            browser::check(
                port(&config.raw["port"]).unwrap(),
                config.raw["urlFilter"].as_str().unwrap(),
            )?;
        }
        if config.target == Target::Chrome && config.request == Request::Launch {
            *profile = Some(BrowserProfile::new()?);
        }
        let mapped = self
            .state
            .lock()
            .unwrap()
            .breakpoints
            .iter()
            .any(|breakpoint| {
                let path = breakpoint["path"]
                    .as_str()
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                same_context(&breakpoint["context"], &config.raw["context"])
                    && breakpoint["enabled"] == true
                    && ![".js", ".cjs", ".mjs"]
                        .iter()
                        .any(|suffix| path.ends_with(suffix))
            });
        let arguments = config.launch_arguments(profile.as_ref().map(BrowserProfile::path), mapped);
        if config.target == Target::Node && config.request == Request::Launch {
            let program = arguments["program"].as_str().unwrap_or_default();
            if !std::fs::metadata(program)?.is_file() {
                return Err(invalid("The Node.js program is not a file."));
            }
        }
        self.ensure_live()?;
        let (adapter, ready) = AdapterProcess::spawn(options)?;
        *process = Some(adapter);
        let port = process
            .as_mut()
            .unwrap()
            .wait_port(ready, || !self.state.lock().unwrap().live())?;
        self.initialize(Channel::Root, port, config.request, arguments)?;
        let mut state = self.state.lock().unwrap();
        state.startup_returned = true;
        self.changed.notify_all();
        Ok(())
    }

    /// Waits for the target channel and coalesces console output while the session is alive.
    fn monitor(&self, process: &mut AdapterProcess) -> io::Result<()> {
        let target_deadline = Instant::now() + TARGET_TIMEOUT;
        let mut state = self.state.lock().unwrap();
        while state.live() {
            if !state.target_ready && Instant::now() >= target_deadline {
                return Err(io::Error::other("No supported debug target connected."));
            }
            let flush = state.output_due.is_some_and(|due| Instant::now() >= due);
            if flush {
                state.output_due = None;
            }
            drop(state);
            if flush {
                (self.publish)();
            }
            process.check_active()?;
            state = self
                .changed
                .wait_timeout(self.state.lock().unwrap(), POLL)
                .unwrap()
                .0;
        }
        Ok(())
    }

    /// Sends both disconnect commands before waiting. Attached targets keep running.
    fn disconnect(&self, terminate: bool) {
        let (channels, worker) = {
            let mut state = self.state.lock().unwrap();
            (
                std::mem::take(&mut state.channels),
                state.target_worker.take(),
            )
        };
        let replies: Vec<_> = channels
            .iter()
            .rev()
            .flatten()
            .filter_map(|connection| {
                connection
                    .request(
                        "disconnect",
                        json!({"terminateDebuggee":terminate,"restart":false}),
                        DISCONNECT_TIMEOUT,
                    )
                    .ok()
            })
            .collect();
        for reply in replies {
            let _ = reply.wait();
        }
        for connection in channels.into_iter().flatten() {
            connection.close();
        }
        if let Some(worker) = worker {
            let _ = worker.join();
        }
    }

    /// Wakes waiting commands after cleanup and keeps the last snapshot for the console.
    fn ended(&self) {
        self.change(|state| {
            state.snapshot["state"] = json!(if state.snapshot.get("error").is_some() {
                "failed"
            } else {
                "terminated"
            });
            state.snapshot["breakpoints"] = json!([]);
            state.output_due = None;
        });
    }

    /// Applies a public state update and publishes a detached snapshot through the backend.
    fn change(&self, update: impl FnOnce(&mut State)) {
        update(&mut self.state.lock().unwrap());
        self.changed.notify_all();
        (self.publish)();
    }

    /// Prevents late initialization or work from repopulating a session that is being closed.
    fn ensure_live(&self) -> io::Result<()> {
        if self.state.lock().unwrap().live() {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "Debug launch cancelled.",
            ))
        }
    }
}

impl State {
    /// Treats teardown as active until the resource owner finishes.
    fn active(&self) -> bool {
        !matches!(
            self.snapshot["state"].as_str(),
            Some("terminated" | "failed")
        )
    }

    /// Restricts execution and socket registration to a session that is accepting work.
    fn live(&self) -> bool {
        self.active() && self.snapshot["state"] != "stopping"
    }

    /// Invalidates all old frames, variables and pause-dependent queries.
    fn increment_epoch(&mut self) {
        self.snapshot["epoch"] = json!(self.snapshot["epoch"].as_u64().unwrap_or_default() + 1);
    }
}
