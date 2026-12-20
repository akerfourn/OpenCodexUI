mod advanced;
mod browser;
mod configuration;
mod dap;
mod import;
mod preferences;
mod process;
mod session;

use std::io;
use std::sync::mpsc::SyncSender;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use serde_json::{Value, json};

use crate::application_wire::{Endpoint, Incoming, invalid};
use crate::cache_profile;
use crate::native_runtime::{Context, required};
use crate::native_worktree_activity::source_guard;

use self::configuration::Configuration;
use self::preferences::Preferences;
use self::session::Session;

/// Owns the debug catalogue, session slot and supervisor tasks for one application connection.
#[derive(Default)]
pub(crate) struct Debugger {
    state: Mutex<State>,
    mutation: Mutex<()>,
    supervisors: Mutex<Vec<JoinHandle<()>>>,
}

#[derive(Default)]
struct State {
    revision: u64,
    preferences: Preferences,
    session: Option<Arc<Session>>,
    closed: bool,
}

impl Debugger {
    /// Loads the debugger catalogue and publishes it alongside native application startup.
    pub fn bootstrap(&self, context: &Context) -> io::Result<()> {
        self.refresh(context)?;
        self.publish(&context.incoming);
        Ok(())
    }

    /// Routes one renderer action with explicit workspace and session identities.
    pub fn execute(self: &Arc<Self>, context: &Context, action: &Value) -> io::Result<Value> {
        match action["kind"].as_str() {
            Some("snapshot") => {
                self.refresh(context)?;
                Ok(self.snapshot())
            }
            Some("previewImport") => import::preview(context, &action["context"]),
            Some("saveConfiguration" | "deleteConfiguration" | "breakpoints" | "watches") => {
                self.persist(context, action)
            }
            Some("start") => self.start(context, required(action, "configurationId")?),
            _ => {
                let session = self
                    .state
                    .lock()
                    .unwrap()
                    .session
                    .clone()
                    .filter(|session| session.snapshot()["id"] == action["sessionId"])
                    .ok_or_else(|| invalid("Debug session expired."))?;
                Ok(session.execute(action)?.unwrap_or_else(|| self.snapshot()))
            }
        }
    }

    /// Supplies close-confirmation activity independent of the selected renderer view.
    pub fn is_active(&self) -> bool {
        self.state
            .lock()
            .unwrap()
            .session
            .as_ref()
            .is_some_and(|session| session.active())
    }

    /// Prevents maintenance from moving a directory still owned by an active debugger.
    pub fn require_idle(&self, source: &str, paths: &[&str]) -> io::Result<()> {
        let state = self.state.lock().unwrap();
        if state
            .session
            .as_ref()
            .is_some_and(|session| session.uses_path(source, paths))
        {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "Stop the debug session in this workspace before continuing.",
            ));
        }
        Ok(())
    }

    /// Begins session shutdown without keeping the application mailbox open.
    pub fn close(&self) {
        let session = {
            let mut state = self.state.lock().unwrap();
            state.closed = true;
            state.session.clone()
        };
        if let Some(session) = session {
            session.stop(None);
        }
    }

    /// Waits for the owned adapter and its channels to release their resources.
    pub fn join(&self) -> io::Result<()> {
        self.close();
        let supervisors = std::mem::take(&mut *self.supervisors.lock().unwrap());
        for task in supervisors {
            task.join()
                .map_err(|_| io::Error::other("Debug session cleanup failed."))?;
        }
        Ok(())
    }

    /// Reloads the committed catalogue so another desktop writer's changes remain visible.
    fn refresh(&self, context: &Context) -> io::Result<()> {
        let _mutation = self.mutation.lock().unwrap();
        let current = preferences::read(context)?;
        self.state.lock().unwrap().preferences = current;
        Ok(())
    }

    /// Publishes preference changes only after the row updates have committed.
    fn persist(&self, context: &Context, action: &Value) -> io::Result<Value> {
        let _mutation = self.mutation.lock().unwrap();
        let preferences = preferences::apply(context, action)?;
        let updated = if action["kind"] == "breakpoints" {
            Some(preferences.breakpoints.clone())
        } else {
            None
        };
        let session = {
            let mut state = self.state.lock().unwrap();
            state.preferences = preferences;
            state.session.clone()
        };
        self.publish(&context.incoming);
        if let (Some(breakpoints), Some(session)) =
            (updated, session.filter(|session| session.active()))
        {
            session.replace_breakpoints(breakpoints)?;
        }
        Ok(self.snapshot())
    }

    /// Checks the current profile, then reserves a single supervisor before any launch work.
    fn start(self: &Arc<Self>, context: &Context, id: &str) -> io::Result<Value> {
        self.refresh(context)?;
        let mut state = self.state.lock().unwrap();
        if state.closed || context.is_stopping() {
            return Err(invalid("Debugger is shutting down."));
        }
        if state
            .session
            .as_ref()
            .is_some_and(|session| session.active())
        {
            return Err(invalid("A debug session is already active."));
        }
        if !context.options["debugAdapterPath"]
            .as_str()
            .is_some_and(|path| !path.is_empty())
        {
            return Err(invalid("The bundled debugger adapter is unavailable."));
        }
        let raw = state
            .preferences
            .configurations
            .iter()
            .find(|raw| raw["id"] == id)
            .ok_or_else(|| invalid("Debug configuration no longer exists."))?;
        Configuration::parse(raw)?;
        let owner = Arc::downgrade(self);
        let sender = context.incoming.clone();
        let session = Arc::new(Session::new(
            raw.clone(),
            state.preferences.breakpoints.clone(),
            move || {
                if let Some(owner) = owner.upgrade() {
                    owner.publish(&sender);
                }
            },
        ));
        state.session = Some(session.clone());
        let mut supervisors = self.supervisors.lock().unwrap();
        supervisors.retain(|task| !task.is_finished());
        drop(state);
        self.publish(&context.incoming);
        let worker = session.clone();
        let launch = context.clone();
        match thread::Builder::new()
            .name("debugger-session".into())
            .spawn(move || {
                worker.supervise(launch.options.clone(), |selected| {
                    let _guard = source_guard(&launch, required(selected, "sourceId")?, false)?;
                    let db = cache_profile::read(&launch.cache).map_err(io::Error::other)?;
                    preferences::authorize(&launch, &db, selected)
                });
            }) {
            Ok(worker) => supervisors.push(worker),
            Err(error) => session.fail_before_launch(error),
        }
        drop(supervisors);
        session.wait_start();
        Ok(self.snapshot())
    }

    /// Returns plain application data suitable for both Electron and headless clients.
    fn snapshot(&self) -> Value {
        self.state.lock().unwrap().snapshot()
    }

    /// Assigns revisions in state order so the UI can discard delayed notices.
    fn publish(&self, output: &SyncSender<Incoming>) {
        let snapshot = {
            let mut state = self.state.lock().unwrap();
            state.revision += 1;
            state.snapshot()
        };
        let _ = output.send(Incoming {
            endpoint: Endpoint::NativeOutput,
            message: Ok(Some(json!({"kind":"notice","notice":{"type":"event","event":{"type":"debug.state","snapshot":snapshot}}}))),
        });
    }
}

impl State {
    /// Captures the same debugger view for a direct response and for a live event.
    fn snapshot(&self) -> Value {
        json!({"revision":self.revision,"preferences":self.preferences,"session":self.session.as_ref().map(|session| session.snapshot())})
    }
}
