use std::io;
use std::path::{Component, Path, PathBuf};

use serde_json::{Map, Value, json};

use crate::application_wire::invalid;

use super::advanced;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Target {
    Node,
    Chrome,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Request {
    Launch,
    Attach,
}

impl Request {
    /// Selects one of the two supported DAP execution methods.
    pub fn parse(value: &Value) -> Option<Self> {
        match value.as_str()? {
            "launch" => Some(Self::Launch),
            "attach" => Some(Self::Attach),
            _ => None,
        }
    }

    /// Returns the name accepted by the standalone adapter.
    pub fn method(self) -> &'static str {
        match self {
            Self::Launch => "launch",
            Self::Attach => "attach",
        }
    }
}

/// A saved JavaScript debugger profile together with its resolved, allowlisted options.
pub(super) struct Configuration<'a> {
    pub raw: &'a Value,
    pub target: Target,
    pub request: Request,
    pub workspace: &'a str,
    advanced: Map<String, Value>,
}

impl<'a> Configuration<'a> {
    /// Validates execution parameters without consulting or starting the adapter.
    pub fn parse(raw: &'a Value) -> io::Result<Self> {
        let target = match raw["target"].as_str() {
            Some("node") => Target::Node,
            Some("chrome") => Target::Chrome,
            _ => return Err(invalid("Invalid debugger configuration.")),
        };
        let request = Request::parse(&raw["request"])
            .ok_or_else(|| invalid("Invalid debugger configuration."))?;
        if raw["adapter"] != "javascript"
            || text(&raw["id"]).is_none()
            || text(&raw["name"]).is_none()
        {
            return Err(invalid("Invalid debugger configuration."));
        }
        if request == Request::Attach && port(&raw["port"]).is_none() {
            return Err(invalid(
                "Specify a local Inspector / remote debugging port between 1 and 65535.",
            ));
        }
        match (target, request) {
            (Target::Node, Request::Launch) if text(&raw["program"]).is_none() => {
                return Err(invalid("Specify the Node.js program to launch."));
            }
            (Target::Chrome, Request::Attach) if text(&raw["urlFilter"]).is_none() => {
                return Err(invalid(
                    "Specify a URL filter identifying the browser target.",
                ));
            }
            (Target::Chrome, Request::Launch) => {
                let url = url::Url::parse(raw["url"].as_str().unwrap_or_default())
                    .map_err(|_| invalid("Invalid URL"))?;
                if !matches!(url.scheme(), "http" | "https" | "file") {
                    return Err(invalid("Unsupported browser URL."));
                }
            }
            _ => {}
        }
        if let Some(args) = raw.get("args")
            && !args.is_null()
            && !args
                .as_array()
                .is_some_and(|args| args.iter().all(Value::is_string))
        {
            return Err(invalid("Program arguments must be an array of strings."));
        }
        let workspace = text(&raw["context"]["workspacePath"])
            .ok_or_else(|| invalid("Invalid debugger workspace."))?;
        let advanced = advanced::resolve(raw.get("advanced"), target, request, workspace)?;
        Ok(Self {
            raw,
            target,
            request,
            workspace,
            advanced,
        })
    }

    /// Builds the root launch arguments. The target channel gets only adapter-provided pending targets.
    pub fn launch_arguments(
        &self,
        browser_profile: Option<&Path>,
        mapped_breakpoints: bool,
    ) -> Value {
        let raw = self.raw;
        let cwd = resolve(self.workspace, raw["cwd"].as_str().unwrap_or("."));
        let compiled = Path::new(self.workspace)
            .join("**/*.{js,cjs,mjs}")
            .to_string_lossy()
            .replace('\\', "/");
        let source_maps = self.advanced.get("sourceMaps") != Some(&Value::Bool(false));
        let runtime_pause = if mapped_breakpoints && source_maps {
            json!([compiled])
        } else {
            json!([])
        };
        let mut args = json!({
            "type": if self.target == Target::Node { "pwa-node" } else { "pwa-chrome" },
            "request":self.request.method(),"name":raw["name"],"cwd":cwd,
            "sourceMaps":true,"pauseForSourceMap":source_maps,"timeout":15000,
            "rootPath":self.workspace,"__workspaceFolder":self.workspace,"autoAttachChildProcesses":false,
            "runtimeSourcemapPausePatterns":runtime_pause,"attachExistingChildren":false,
            "resolveSourceMapLocations":["**","!**/node_modules/**"],
            "outFiles":[compiled,"!**/node_modules/**"],
        });
        args.as_object_mut().unwrap().extend(self.advanced.clone());
        if self.target == Target::Chrome {
            args["webRoot"] = json!(resolve(
                self.workspace,
                raw["webRoot"].as_str().unwrap_or(".")
            ));
        }
        if self.request == Request::Attach {
            args["address"] = json!("127.0.0.1");
            args["port"] = raw["port"].clone();
            args["restart"] = json!(false);
            if self.target == Target::Chrome {
                args["urlFilter"] = raw["urlFilter"].clone();
                args["targetSelection"] = json!("automatic");
            }
            return args;
        }
        let argv = raw["args"].as_array().cloned().unwrap_or_default();
        if self.target == Target::Node {
            args["program"] = json!(resolve(&cwd, raw["program"].as_str().unwrap_or_default()));
            args["args"] = json!(argv);
            args["runtimeExecutable"] = json!(
                raw["runtime"]
                    .as_str()
                    .filter(|value| !value.is_empty())
                    .unwrap_or("node")
            );
            args["console"] = json!("internalConsole");
            args["outputCapture"] = json!("std");
            args["env"]["ELECTRON_RUN_AS_NODE"] = Value::Null;
            if args["stopOnEntry"].is_null() {
                args["stopOnEntry"] = json!(false);
            }
        } else {
            args["url"] = raw["url"].clone();
            if let Some(runtime) = raw["runtime"].as_str().filter(|value| !value.is_empty()) {
                args["runtimeExecutable"] = json!(runtime);
            }
            args["userDataDir"] = json!(browser_profile);
            args["includeDefaultArgs"] = json!(true);
            args["runtimeArgs"] = json!(argv);
        }
        args
    }
}

/// Parses the explicit local attach port.
pub(super) fn port(value: &Value) -> Option<u16> {
    value
        .as_u64()
        .and_then(|number| u16::try_from(number).ok())
        .filter(|port| *port > 0)
}

/// Retains the literal content of a meaningful field.
pub(super) fn text(value: &Value) -> Option<&str> {
    value.as_str().filter(|value| !value.trim().is_empty())
}

/// Resolves ordinary dot components within the host's path space without following symlinks.
pub(super) fn resolve(base: &str, path: &str) -> String {
    let joined = Path::new(base).join(path);
    let mut resolved = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir if resolved.file_name().is_some() => {
                resolved.pop();
            }
            Component::ParentDir => {}
            _ => resolved.push(component),
        }
    }
    resolved.to_string_lossy().into_owned()
}

/// Expands only profile-owned workspace variables, recording each unsupported substitution.
pub(super) fn expand(value: &str, workspace: &str) -> Result<String, Vec<String>> {
    let mut source = value;
    let mut result = String::new();
    let mut unknown = Vec::new();
    let basename = Path::new(workspace)
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or_default();
    while let Some((head, tail)) = source.split_once("${") {
        let Some((variable, rest)) = tail.split_once('}') else {
            break;
        };
        result.push_str(head);
        match variable {
            "workspaceFolder" => result.push_str(workspace),
            "workspaceFolderBasename" => result.push_str(basename),
            "pathSeparator" | "/" => result.push(std::path::MAIN_SEPARATOR),
            "" => result.push_str("${}"),
            _ => unknown.push(format!("${{{variable}}}")),
        }
        source = rest;
    }
    result.push_str(source);
    if unknown.is_empty() {
        Ok(result)
    } else {
        Err(unknown)
    }
}
