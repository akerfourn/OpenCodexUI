use std::io;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::application_wire::invalid;

use super::{Channel, POLL, Session};
use crate::native_debug::{
    configuration::Request,
    dap::{Connection, Notice},
};

const RPC_TIMEOUT: Duration = Duration::from_secs(15);

impl Session {
    /// Performs launch and configuration concurrently on the root or required target connection.
    pub(super) fn initialize(
        self: &Arc<Self>,
        channel: Channel,
        port: u16,
        request: Request,
        arguments: Value,
    ) -> io::Result<()> {
        self.ensure_live()?;
        let weak = Arc::downgrade(self);
        let socket = Connection::connect(port, move |notice| {
            if let Some(session) = weak.upgrade() {
                match notice {
                    Notice::Event(event) => session.event(channel, &event),
                    Notice::Request(message) => session.reverse(channel, port, &message),
                    Notice::Closed(error) => session.stop(Some(error.to_string())),
                }
            }
        })?;
        {
            let mut state = self.state.lock().unwrap();
            if !state.live() {
                drop(state);
                socket.close();
                return Err(cancelled());
            }
            state.channels[channel as usize] = Some(socket.clone());
        }
        let capabilities = self.call(&socket,"initialize",json!({"clientID":"opencodexui","clientName":"OpenCodexUI",
            "adapterID":"javascript","linesStartAt1":true,"columnsStartAt1":true,"pathFormat":"path",
            "supportsVariableType":true,"supportsVariablePaging":true,"supportsRunInTerminalRequest":false,
            "supportsStartDebuggingRequest":true}))?;
        if !capabilities.is_object() {
            return Err(invalid(
                "The debugger returned invalid adapter capabilities.",
            ));
        }
        let launch = socket.request(request.method(), arguments, RPC_TIMEOUT)?;
        let deadline = Instant::now() + RPC_TIMEOUT;
        let mut acknowledged = false;
        loop {
            self.ensure_live()?;
            let state = self.state.lock().unwrap();
            if state.initialized[channel as usize] {
                break;
            }
            if Instant::now() >= deadline {
                return Err(io::Error::other("Debugger did not signal initialization."));
            }
            if acknowledged {
                drop(self.changed.wait_timeout(state, POLL).unwrap());
            } else {
                drop(state);
                acknowledged = launch.wait_for(POLL)?.is_some();
            }
        }
        self.configure_breakpoints(channel, &socket)?;
        if capabilities["supportsConfigurationDoneRequest"] == true {
            self.call(&socket, "configurationDone", json!({}))?;
        }
        while !acknowledged {
            self.ensure_live()?;
            acknowledged = launch.wait_for(POLL)?.is_some();
        }
        if channel == Channel::Target {
            self.change(|state| {
                if state.live() {
                    state.target_ready = true;
                    state.snapshot["capabilities"] = capabilities;
                    if state.snapshot["state"] != "paused" {
                        state.snapshot["state"] = json!("running");
                    }
                }
            });
        }
        Ok(())
    }

    /// Waits for setup RPCs without losing cancellation during a silent adapter operation.
    pub(super) fn call(
        &self,
        connection: &Arc<Connection>,
        method: &'static str,
        params: Value,
    ) -> io::Result<Value> {
        self.ensure_live()?;
        let reply = connection.request(method, params, RPC_TIMEOUT)?;
        loop {
            self.ensure_live()?;
            if let Some(result) = reply.wait_for(POLL)? {
                return Ok(result);
            }
        }
    }

    /// Accepts only the adapter's one required pending target on its private listener.
    fn reverse(self: &Arc<Self>, channel: Channel, port: u16, message: &Value) {
        let mut state = self.state.lock().unwrap();
        let Some(socket) = state.channels[channel as usize].clone() else {
            return;
        };
        let command = message["command"].as_str().unwrap_or_default();
        if command != "startDebugging" {
            drop(state);
            let _ = socket.respond(message,Err(invalid(&format!("Unsupported reverse request: {command}. Interactive terminals are not supported."))));
            return;
        }
        if state.target_reserved || !state.live() {
            drop(state);
            self.output(json!({"category":"stderr","text":"Additional debug target ignored: this version does not support workers or child processes.\n"}));
            let _ = socket.respond(
                message,
                Err(invalid(
                    "Only one debug target is supported (no workers or child processes).",
                )),
            );
            return;
        }
        let args = &message["arguments"];
        let target = &args["configuration"];
        let target_request = Request::parse(&args["request"]);
        if channel != Channel::Root
            || !target["__pendingTargetId"].is_string()
            || target_request.is_none()
        {
            drop(state);
            let _ = socket.respond(message, Err(invalid("Invalid js-debug target request.")));
            self.stop(Some("Invalid js-debug target request.".into()));
            return;
        }
        state.target_reserved = true;
        drop(state);
        if let Err(error) = socket.respond(message, Ok(())) {
            self.stop(Some(error.to_string()));
            return;
        }
        let mut state = self.state.lock().unwrap();
        if !state.live() {
            return;
        }
        let session = self.clone();
        let configuration = target.clone();
        let request = target_request.unwrap();
        match thread::Builder::new()
            .name("debugger-target".into())
            .spawn(move || {
                if let Err(error) =
                    session.initialize(Channel::Target, port, request, configuration)
                {
                    session.stop(Some(error.to_string()));
                }
            }) {
            Ok(worker) => state.target_worker = Some(worker),
            Err(error) => {
                drop(state);
                self.stop(Some(error.to_string()));
            }
        }
    }
}

/// Keeps startup shutdown distinct from an adapter failing to accept a target.
fn cancelled() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "Debug launch cancelled.")
}
