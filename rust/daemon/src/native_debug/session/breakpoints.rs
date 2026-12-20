use std::collections::BTreeMap;
use std::io;
use std::sync::Arc;

use serde_json::{Value, json};

use crate::native_debug::{configuration, dap::Connection, preferences::same_context};

use super::{Channel, Session, State};

impl Session {
    /// Applies current workspace breakpoints to the launch template and running target.
    pub fn replace_breakpoints(&self, breakpoints: Vec<Value>) -> io::Result<()> {
        self.state.lock().unwrap().breakpoints = breakpoints;
        for channel in [Channel::Root, Channel::Target] {
            let connected = {
                let state = self.state.lock().unwrap();
                if state.initialized[channel as usize] {
                    state.channels[channel as usize].clone()
                } else {
                    None
                }
            };
            if let Some(connected) = connected {
                self.configure_breakpoints(channel, &connected)?;
            }
        }
        Ok(())
    }

    /// Serializes full source-file replacements and reconciles verification emitted before replies.
    pub(super) fn configure_breakpoints(
        &self,
        channel: Channel,
        connection: &Arc<Connection>,
    ) -> io::Result<()> {
        let _applying = self.applying_breakpoints.lock().unwrap();
        self.ensure_live()?;
        if channel == Channel::Target {
            self.state.lock().unwrap().early_breakpoints = Some(BTreeMap::new());
        }
        let result = self.apply_sources(connection);
        if channel == Channel::Target {
            self.change(|state| {
                let early = state.early_breakpoints.take().unwrap_or_default();
                if state.live()
                    && let Ok(statuses) = &result
                {
                    let mut statuses = statuses.clone();
                    for status in &mut statuses {
                        if let Some(adapter) =
                            status["adapterId"].as_u64().and_then(|id| early.get(&id))
                        {
                            update_status(status, adapter);
                        }
                    }
                    state.snapshot["breakpoints"] = json!(statuses);
                }
            });
        }
        result.map(drop)
    }

    /// Sends empty sets for previously configured sources whose breakpoints were removed.
    fn apply_sources(&self, connection: &Arc<Connection>) -> io::Result<Vec<Value>> {
        let (workspace, files, relevant) = {
            let mut state = self.state.lock().unwrap();
            let context = &state.snapshot["configuration"]["context"];
            let relevant: Vec<_> = state
                .breakpoints
                .iter()
                .filter(|entry| same_context(&entry["context"], context))
                .cloned()
                .collect();
            let workspace = context["workspacePath"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            state.configured_paths.extend(
                relevant
                    .iter()
                    .filter_map(|entry| entry["path"].as_str().map(str::to_owned)),
            );
            (workspace, state.configured_paths.clone(), relevant)
        };
        let mut statuses = Vec::new();
        for file in files {
            let enabled = relevant
                .iter()
                .filter(|entry| entry["path"] == file && entry["enabled"] == true)
                .collect::<Vec<_>>();
            let breakpoints = enabled
                .iter()
                .map(|entry| {
                    let mut breakpoint = json!({"line":entry["line"]});
                    if let Some(condition) = entry["condition"]
                        .as_str()
                        .filter(|condition| !condition.is_empty())
                    {
                        breakpoint["condition"] = json!(condition);
                    }
                    breakpoint
                })
                .collect::<Vec<_>>();
            let result = self.call(connection,"setBreakpoints",json!({"source":{"path":configuration::resolve(&workspace,&file)},"breakpoints":breakpoints}))?;
            for (index, entry) in enabled.into_iter().enumerate() {
                let adapter = &result["breakpoints"][index];
                let mut status = json!({"id":entry["id"]});
                if let Some(id) = adapter.get("id") {
                    status["adapterId"] = id.clone();
                }
                update_status(&mut status, adapter);
                statuses.push(status);
            }
        }
        Ok(statuses)
    }
}

impl State {
    /// Correlates events with both existing and in-flight target breakpoint records.
    pub(super) fn update_breakpoint(&mut self, event: &Value) {
        let adapter = &event["breakpoint"];
        let Some(id) = adapter["id"].as_u64() else {
            return;
        };
        if let Some(early) = &mut self.early_breakpoints
            && event["reason"] != "removed"
            && early.len() < 1000
        {
            early.insert(id, adapter.clone());
        }
        if let Some(status) = self.snapshot["breakpoints"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|status| status["adapterId"] == id)
        {
            update_status(status, adapter);
        }
    }
}

/// Refreshes the verification fields independently from OpenCodexUI's saved breakpoint identity.
fn update_status(status: &mut Value, adapter: &Value) {
    status["verified"] = json!(adapter["verified"] == true);
    for field in ["line", "message"] {
        if let Some(value) = adapter.get(field) {
            status[field] = value.clone();
        } else {
            status.as_object_mut().unwrap().remove(field);
        }
    }
}
