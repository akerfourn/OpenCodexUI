use std::collections::{HashMap, HashSet};
use std::io;
use std::path::Path;

use serde_json::{Value, json};

use crate::application_catalog::Source;
use crate::application_wire::invalid;
use crate::json_file::JsonFile;
use crate::native_git_worktrees::literal_directory;
use crate::profile_settings;

const MAX_ROOTS: usize = 100;
const MAX_FIELD_LENGTH: usize = 100;
const INVALID_ROOT: &str =
    "Workspace storage requires unique identities, a source, a label and an absolute path.";

/// Validates saved workspace storage without resolving paths against the desktop filesystem.
pub(crate) fn normalize(roots: &Value) -> Result<Value, &'static str> {
    let roots = roots
        .as_array()
        .filter(|roots| roots.len() <= MAX_ROOTS)
        .ok_or("Workspace storage requires at most 100 roots.")?;
    let mut ids = HashSet::new();
    let mut paths = HashSet::new();
    let mut defaults = HashMap::new();
    let mut result = Vec::new();
    for root in roots {
        let id = root["id"]
            .as_str()
            .filter(|id| valid_id(id) && ids.insert(*id))
            .ok_or(INVALID_ROOT)?;
        let source = root["sourceId"]
            .as_str()
            .filter(|id| !id.is_empty())
            .ok_or(INVALID_ROOT)?;
        let label = root["label"]
            .as_str()
            .map(str::trim)
            .filter(|label| !label.is_empty() && label.encode_utf16().count() <= MAX_FIELD_LENGTH)
            .ok_or(INVALID_ROOT)?;
        let path = source_path(root["path"].as_str().ok_or(INVALID_ROOT)?)?;
        let is_default = root["isDefault"].as_bool().ok_or(INVALID_ROOT)?;
        if !paths.insert((source, path.clone())) {
            return Err("This workspace storage path is already configured for this source.");
        }
        *defaults.entry(source).or_insert(0) += usize::from(is_default);
        result.push(
            json!({"id":id,"sourceId":source,"label":label,"path":path,"isDefault":is_default}),
        );
    }
    if defaults.values().any(|count| *count != 1) {
        return Err("Each configured source requires exactly one default workspace storage root.");
    }
    Ok(json!(result))
}

/// Restricts storage IDs to the portable characters accepted by the settings panel.
fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_FIELD_LENGTH
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

/// Parses POSIX, drive and UNC paths independently of the host running the daemon.
fn source_path(input: &str) -> Result<String, &'static str> {
    if input.trim() != input || input.contains(['\0', '\r', '\n']) {
        return Err("Workspace requires a normalized absolute source path.");
    }
    if input.starts_with('/') {
        return Ok(join("/", input, '/'));
    }
    let path = input.replace('/', "\\");
    if let [drive, b':', b'\\', ..] = path.as_bytes()
        && drive.is_ascii_alphabetic()
    {
        return Ok(join(&path[..3], &path[3..], '\\'));
    }
    if let Some(share) = input.strip_prefix("\\\\") {
        let mut parts = share.splitn(3, ['\\', '/']);
        if let (Some(server), Some(folder)) = (parts.next(), parts.next())
            && !matches!(server, "" | "." | "?" | "..")
            && !matches!(folder, "" | "." | "..")
        {
            return Ok(join(
                &format!("\\\\{server}\\{folder}\\"),
                parts.next().unwrap_or_default(),
                '\\',
            ));
        }
    }
    Err("Workspace requires an absolute path in its source.")
}

/// Removes dot components and resolves parent components inside the same source root.
fn join(prefix: &str, path: &str, separator: char) -> String {
    let portable = if separator == '\\' {
        path.replace('/', "\\")
    } else {
        path.to_owned()
    };
    let mut segments = Vec::new();
    for segment in portable.split(separator) {
        match segment {
            "" | "." => {}
            ".." => {
                segments.pop();
            }
            _ => segments.push(segment),
        }
    }
    let mut normalized = String::from(prefix);
    normalized.push_str(&segments.join(if separator == '/' { "/" } else { "\\" }));
    if !segments.is_empty() && portable.ends_with(separator) {
        normalized.push(separator);
    }
    normalized
}

/// Loads and updates the newest saved profile while excluding concurrent settings changes.
pub(crate) fn initialize(settings: &JsonFile, profile: &Path, cache: &Path) -> io::Result<Value> {
    let guard = settings.open_lock()?;
    guard.lock()?;
    let mut current = profile_settings::load(settings.read_checked()?);
    profile_settings::resolve_default_source(&mut current, cache);
    if seed(&mut current, profile, &Source::list(cache)?)? {
        settings.write(&current)?;
    }
    Ok(current)
}

/// Seeds local worktree storage once, preserving choices already saved for that source.
fn seed(settings: &mut Value, profile: &Path, sources: &[Source]) -> io::Result<bool> {
    if settings["defaultWorkspaceRootInitialized"] == true {
        return Ok(false);
    }
    let source = sources
        .iter()
        .filter(|source| source.kind == "local")
        .find(|source| settings["defaultSourceId"] == source.id)
        .or_else(|| sources.iter().find(|source| source.kind == "local"));
    let Some(source) = source else {
        return Ok(false);
    };
    let mut roots = settings["workspaceRoots"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    if !roots.iter().any(|root| root["sourceId"] == source.id) {
        let id = std::iter::once("app-data".to_owned())
            .chain((1..=MAX_ROOTS).map(|suffix| format!("app-data-{suffix}")))
            .find(|id| !roots.iter().any(|root| root["id"] == *id))
            .ok_or_else(|| invalid("Workspace storage requires at most 100 roots."))?;
        let path = profile.join("workspaces");
        roots.push(json!({"id":id,"sourceId":source.id,"label":"OpenCodexUI","path":path,"isDefault":true}));
        let normalized = normalize(&json!(roots)).map_err(invalid)?;
        std::fs::create_dir_all(&path)?;
        literal_directory(&path)?;
        settings["workspaceRoots"] = normalized;
    }
    settings["defaultWorkspaceRootInitialized"] = json!(true);
    Ok(true)
}
