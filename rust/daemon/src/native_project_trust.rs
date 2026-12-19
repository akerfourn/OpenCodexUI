use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::Path;
use std::sync::Mutex;

use serde_json::{Value, json};

use crate::application_wire::invalid;
use crate::json_file::JsonFile;
use crate::native_runtime::{Context, required};
use crate::native_source_permissions::user_layer;
use crate::native_worktree_activity::source_guard;
use crate::{cache_profile, source_files};

const WARNING: &str = "Project-local config, hooks, and exec policies are disabled";

/// Keeps each warning tied to the source whose configuration Codex identified.
#[derive(Default)]
pub(crate) struct ProjectTrust {
    state: Mutex<Warnings>,
}

#[derive(Default)]
struct Warnings {
    lines: BTreeMap<String, String>,
    pending: BTreeMap<String, BTreeSet<String>>,
}

impl ProjectTrust {
    /// Buffers one source's warning until Codex supplies the directory and its trust instruction.
    pub fn observe(&self, source: &str, message: &str) -> Option<Value> {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        let lines = state.lines.entry(source.to_owned()).or_default();
        if let Some(start) = message.find(WARNING) {
            lines.clear();
            lines.push_str(&message[start..]);
        } else if !lines.is_empty() {
            lines.push('\n');
            lines.push_str(message);
        }
        if lines.len() > 16_384 {
            lines.clear();
        }
        let (path, folders) = parse(lines)?;
        lines.clear();
        let sources = state.pending.entry(path.clone()).or_default();
        sources.insert(source.to_owned()).then(|| json!({
            "type":"project.trust.required","sourceId":source,"projectPath":path,"disabledFolders":folders
        }))
    }

    /// Drops an incomplete log message when its engine connection ends.
    pub fn disconnected(&self, source: &str) {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .lines
            .remove(source);
    }

    /// Returns only sources that have requested trust for this exact path.
    fn pending_sources(&self, path: &str) -> BTreeSet<String> {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .pending
            .get(path)
            .cloned()
            .unwrap_or_default()
    }

    /// Clears the selected request without affecting another source at the same path.
    fn complete(&self, source: &str, path: &str) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(sources) = state.pending.get_mut(path) {
            sources.remove(source);
            if sources.is_empty() {
                state.pending.remove(path);
            }
        }
    }
}

/// Parses the known warning body from both stderr and structured configWarning notices.
fn parse(message: &str) -> Option<(String, Vec<String>)> {
    let (_, body) = message.split_once(WARNING)?;
    let (offset, verb) = body
        .match_indices("add ")
        .find(|(offset, _)| *offset == 0 || body[..*offset].ends_with(char::is_whitespace))?;
    let instruction = &body[offset + verb.len()..];
    let (path, file) = instruction.split_once(" as a trusted project in ")?;
    let path = path.trim();
    if path.is_empty()
        || path.contains(['\n', '\r', '\0', '\u{1b}'])
        || !file.contains("config.toml")
    {
        return None;
    }
    let folders = body
        .lines()
        .filter_map(|line| {
            let (index, folder) = line.trim().split_once(". ")?;
            let folder = folder.trim();
            (index.parse::<u32>().is_ok() && !folder.is_empty()).then(|| folder.to_owned())
        })
        .collect();
    Some((path.to_owned(), folders))
}

/// Applies or dismisses one explicit trust decision on the owning Codex source.
pub(crate) fn execute(context: &Context, request: &Value, dismiss: bool) -> io::Result<Value> {
    let path = request["projectPath"]
        .as_str()
        .map(crate::project_tasks::trim)
        .unwrap_or_default();
    if path.is_empty() {
        return Ok(json!({"ok":true}));
    }
    let source = resolve(context, request["sourceId"].as_str(), path)?;
    if !dismiss {
        trust(context, &source, path)?;
    }
    context.project_trust.complete(&source, path);
    context.emit(json!({"type":"project.trust.completed","sourceId":source,"projectPath":path}))?;
    Ok(json!({"ok":true}))
}

/// Supports older callers when precisely one registered or pending source owns the path.
fn resolve(context: &Context, requested: Option<&str>, path: &str) -> io::Result<String> {
    let database = cache_profile::read(&context.cache).map_err(io::Error::other)?;
    let mut statement = database
        .prepare(
            "SELECT source_id FROM projects WHERE path=?1 AND source_id IS NOT NULL
         UNION SELECT source_id FROM project_workspaces
               WHERE path=?1 AND source_id IS NOT NULL AND removed_at IS NULL",
        )
        .map_err(io::Error::other)?;
    let rows = statement
        .query_map([path], |row| row.get::<_, String>(0))
        .map_err(io::Error::other)?;
    let mut sources = context.project_trust.pending_sources(path);
    for row in rows {
        sources.insert(row.map_err(io::Error::other)?);
    }
    if let Some(source) = requested {
        return sources.take(source).ok_or_else(|| {
            invalid("The selected source does not own this project trust request.")
        });
    }
    if sources.len() != 1 {
        return Err(invalid(
            "Select the source that owns this project trust request.",
        ));
    }
    Ok(sources.pop_first().expect("unique source"))
}

/// Edits one literal project key in the selected source's user configuration.
fn trust(context: &Context, source: &str, path: &str) -> io::Result<()> {
    let _source_guard = source_guard(context, source, false)?;
    let client = context.connect(Some(source), false, false, false)?;
    source_files::literal_directory(&client, path)?;
    let directory = Path::new(required(&context.options, "userDataPath")?);
    let lock = JsonFile::new(directory, "source-permissions.json").open_lock()?;
    lock.lock()?;
    let database = cache_profile::read(&context.cache).map_err(io::Error::other)?;
    client.verify_current(&database)?;
    let params = json!({"workingDirectory":path,"includeLayers":true});
    let before = client.call("opencodex/config/read", params.clone())?;
    if client.paths.trusted(&before["config"]["projects"], path) {
        return Ok(());
    }
    let layer = user_layer(&before)?;
    let file = required(&layer["name"], "file")?;
    client.paths.validate(file)?;
    let key = format!("projects.{}.trust_level", json!(path));
    let result = client.call(
        "opencodex/config/batchWrite",
        json!({
            "edits":[{"keyPath":key,"value":"trusted","mergeStrategy":"upsert"}],
            "expectedVersion":required(layer,"version")?,"filePath":file,"reloadUserConfig":true
        }),
    )?;
    if result["status"] != "ok" || result["filePath"] != file {
        return Err(invalid(
            "The source did not acknowledge trust for the selected project.",
        ));
    }
    let confirmed = client.call("opencodex/config/read", params)?;
    if !client.paths.trusted(&confirmed["config"]["projects"], path) {
        return Err(invalid(
            "Codex did not load the requested project trust. Check its configuration.",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_trust_warning_should_keep_identical_paths_separate_when_sources_share_a_spelling() {
        let trust = ProjectTrust::default();
        let path = "/work/repo.one";
        assert!(trust.observe("first", WARNING).is_none());
        assert!(
            trust
                .observe("first", "    1. /work/repo.one/.codex")
                .is_none()
        );
        let first = trust.observe("first", "To load project config, add /work/repo.one as a trusted project in /home/fixture/.codex/config.toml.").unwrap();
        assert_eq!(
            first,
            json!({"type":"project.trust.required","sourceId":"first",
            "projectPath":path,"disabledFolders":["/work/repo.one/.codex"]})
        );
        let warning = format!(
            "{WARNING}\n To load it, add {path} as a trusted project in /other/config.toml."
        );
        assert!(trust.observe("first", &warning).is_none());
        assert!(trust.observe("second", &warning).is_some());
        trust.complete("first", path);
        assert_eq!(
            trust.pending_sources(path),
            BTreeSet::from(["second".to_owned()])
        );
    }
}
