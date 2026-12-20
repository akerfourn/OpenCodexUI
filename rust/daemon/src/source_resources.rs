use std::io;
use std::sync::OnceLock;

use serde::Serialize;
use serde_json::{Value, json};

use crate::application_catalog::Source;
use crate::application_wire::invalid;
use crate::native_runtime::{Context, required};
use crate::source_launch::Launch;

#[cfg(unix)]
mod posix;
#[cfg(windows)]
pub(crate) mod windows;

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Priority {
    Normal,
    Low,
    Idle,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Policy {
    priority: Priority,
    cpu_limit_percent: Option<u32>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Capabilities {
    priority: bool,
    cpu_limit: bool,
    cpu_limit_unavailable_reason: Option<&'static str>,
}

/// Returns the saved local policy and measured host support without starting a source.
pub(crate) fn read(context: &Context, request: &Value) -> io::Result<Value> {
    let id = required(request, "sourceId")?;
    let source = Source::select(&context.cache, Some(id), &context.settings)?;
    if source.kind != "local" {
        return Err(invalid(
            "Resource controls are supported only for local sources.",
        ));
    }
    let policy = Policy::stored(&source)?;
    Ok(json!({"settings":policy,"capabilities":capabilities()}))
}

impl Policy {
    /// Reads an optional saved policy, preserving the historical unlimited default.
    pub fn stored(source: &Source) -> io::Result<Self> {
        if source.settings["resources"].is_null() {
            return Ok(Self {
                priority: Priority::Normal,
                cpu_limit_percent: None,
            });
        }
        if source.kind != "local" {
            return Err(invalid(
                "Resource controls are supported only for local sources.",
            ));
        }
        Self::parse(&source.settings["resources"])
    }

    /// Parses explicit settings before they can be stored or passed to an OS launcher.
    pub fn parse(value: &Value) -> io::Result<Self> {
        if !value.is_object() {
            return Err(invalid("Invalid source resource settings."));
        }
        let priority = match value["priority"].as_str() {
            Some("normal") => Priority::Normal,
            Some("low") => Priority::Low,
            Some("idle") => Priority::Idle,
            _ => return Err(invalid("Source priority must be normal, low or idle.")),
        };
        let cpu_limit_percent = match value.get("cpuLimitPercent") {
            Some(Value::Null) => None,
            Some(value) => value
                .as_f64()
                .filter(|value| (1.0..=100.0).contains(value) && value.fract() == 0.0)
                .map(|value| Some(value as u32))
                .ok_or_else(invalid_cpu)?,
            None => return Err(invalid_cpu()),
        };
        Ok(Self {
            priority,
            cpu_limit_percent,
        })
    }

    /// Checks the selected host controls while allowing unconditional reset to the defaults.
    pub fn require_supported(self) -> io::Result<()> {
        if self.is_default() {
            return Ok(());
        }
        let supported = capabilities();
        if self.priority != Priority::Normal && !supported.priority {
            return Err(invalid(
                "Process priority control is unavailable on this host. Reset the source resource settings.",
            ));
        }
        if self.cpu_limit_percent.is_some() && !supported.cpu_limit {
            return Err(invalid(
                "CPU limits are unavailable on this host. Reset the source resource settings or restore the required OS facilities.",
            ));
        }
        Ok(())
    }

    /// Keeps the ordinary source launcher when no process resource policy was selected.
    pub fn is_default(self) -> bool {
        self.priority == Priority::Normal && self.cpu_limit_percent.is_none()
    }

    /// Wraps POSIX commands in native scheduling controls before they enter the app-server relay.
    pub fn configure(self, launch: Launch) -> io::Result<Launch> {
        self.require_supported()?;
        #[cfg(unix)]
        return Ok(posix::command(self, launch));
        #[cfg(not(unix))]
        Ok(launch)
    }
}

/// Shares a lazy probe between settings reads and source starts.
fn capabilities() -> &'static Capabilities {
    static RESULT: OnceLock<Capabilities> = OnceLock::new();
    RESULT.get_or_init(|| {
        #[cfg(windows)]
        return windows::detect();
        #[cfg(unix)]
        return posix::detect();
        #[cfg(not(any(windows, unix)))]
        Capabilities {
            priority: false,
            cpu_limit: false,
            cpu_limit_unavailable_reason: Some("platformUnsupported"),
        }
    })
}

/// Reports an invalid percentage using the same range as the desktop control.
fn invalid_cpu() -> io::Error {
    invalid("The CPU limit must be null or an integer between 1 and 100 percent.")
}

#[cfg(target_os = "linux")]
pub(crate) use posix::probe_current_cpu_group;
