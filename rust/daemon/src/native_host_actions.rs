use std::io;

use serde_json::{Value, json};

use crate::application_catalog::Source;
use crate::application_wire::invalid;
use crate::native_profile::string;
use crate::native_runtime::{Context, required};
use crate::{cache_profile, native_tool_context, native_workspace};

/// Identifies source-aware file manager, IDE, terminal and URL actions.
pub(crate) fn supports(method: &str) -> bool {
    matches!(
        method,
        "system.openLink"
            | "system.openLinkFolder"
            | "system.openProject"
            | "system.openProjectFolder"
            | "system.openProjectTerminal"
    )
}

/// Resolves source preferences and returns only the native effect for the desktop shell to perform.
pub(crate) fn plan(context: &Context, request: &Value, method: &str) -> io::Result<Option<Value>> {
    if method == "system.openLink"
        && request["href"]
            .as_str()
            .is_some_and(|href| href.trim().is_empty())
    {
        return Ok(None);
    }
    let (source, path) = selection(context, request)?;
    let local = source.as_ref().is_some_and(Source::has_local_access);
    match method {
        "system.openLink" => {
            let href = required(request, "href")?.trim();
            let folder_command = command(source.as_ref(), "openFolderCommand");
            let file_command = command(source.as_ref(), "openFileCommand");
            let project = if source.is_none() || local {
                path.as_deref()
                    .or_else(|| string(&context.options["projectPath"]))
            } else {
                None
            };
            let mut effect = json!({"type":"openExternalLink","href":href,"projectPath":project,"command":file_command});
            if local {
                let mode = if context.settings["folderOpeningMode"] == "system" {
                    "system"
                } else {
                    "external"
                };
                effect["folders"] = json!({"mode":mode,"command":folder_command});
            }
            Ok(Some(effect))
        }
        "system.openLinkFolder" => {
            if source.is_none() {
                return Err(invalid(
                    "Opening a link's folder requires an explicit local source.",
                ));
            }
            if !local {
                return Err(invalid(
                    "This source's folders are not accessible on the host.",
                ));
            }
            let href = request["href"]
                .as_str()
                .ok_or_else(|| invalid("Expected href."))?;
            Ok(Some(
                json!({"type":"openExternalLink","href":href,"projectPath":path,"command":null,
                "folders":{"mode":"system","command":null,"containing":true}}),
            ))
        }
        "system.openProject" => {
            let Some(command) = command(source.as_ref(), "openFolderCommand") else {
                return Ok(None);
            };
            let path = path.ok_or_else(|| invalid("Expected projectPath."))?;
            Ok(Some(
                json!({"type":"openExternalLink","href":path,"projectPath":path,"command":command}),
            ))
        }
        "system.openProjectFolder" | "system.openProjectTerminal" => {
            if source.as_ref().is_none_or(|source| source.kind != "local") {
                return Ok(None);
            }
            let path = path.ok_or_else(|| invalid("Expected projectPath."))?;
            let action = if method == "system.openProjectFolder" {
                "openProjectFolder"
            } else {
                "openProjectTerminal"
            };
            Ok(Some(json!({"type":action,"path":path})))
        }
        _ => Err(invalid("Unknown native opener action.")),
    }
}

/// Uses the persisted workspace as the authority for a request that captured a workspace ID.
fn selection(context: &Context, request: &Value) -> io::Result<(Option<Source>, Option<String>)> {
    let path = string(&request["projectPath"]).map(str::to_owned);
    if let Some(workspace) = string(&request["workspaceId"]) {
        let database = cache_profile::read(&context.cache).map_err(io::Error::other)?;
        let current = native_workspace::snapshot(&database, workspace)?;
        let mut selected = request.clone();
        if path.is_none() {
            selected["projectPath"] = current["path"].clone();
        }
        let (path, source) = native_tool_context::checkout(context, &selected)?;
        return Ok((Some(source), Some(path)));
    }
    let source = match &request["sourceId"] {
        Value::Null => None,
        Value::String(source) => Some(Source::select(
            &context.cache,
            Some(source),
            &context.settings,
        )?),
        _ => return Err(invalid("Expected a source identity.")),
    };
    Ok((source, path))
}

/// Restricts desktop opener commands to sources that explicitly share host paths.
fn command<'a>(source: Option<&'a Source>, field: &str) -> Option<&'a str> {
    source
        .filter(|source| source.has_local_access())
        .and_then(|source| string(&source.settings[field]))
}
