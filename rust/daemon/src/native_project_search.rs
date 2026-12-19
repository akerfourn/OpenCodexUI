use std::collections::{HashMap, VecDeque};
use std::io;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::application_catalog::Source;
use crate::application_wire::invalid;
use crate::native_runtime::{Connected, Context};
use crate::native_tool_context::checkout;
use crate::native_worktree_activity::source_guard;
use crate::source_paths::SourcePaths;

const DIRECTORY_BATCH_SIZE: usize = 8;
const MAX_DIRECTORIES: usize = 4096;
const MAX_FILES: usize = 25_000;
const INDEX_TTL: Duration = Duration::from_secs(30);
const MAX_CACHED_INDEXES: usize = 8;

/// Reuses complete or in-flight filesystem indexes during one autocomplete session.
#[derive(Default)]
pub(crate) struct FileIndexes {
    indexes: Mutex<HashMap<String, Arc<IndexCell>>>,
}

type IndexCell = OnceLock<Result<FileIndex, String>>;

struct FileIndex {
    created: Instant,
    files: Vec<Value>,
}

impl FileIndexes {
    /// Bounds retained indexes and allows independent sources to build in parallel.
    fn get(&self, key: String) -> io::Result<Arc<IndexCell>> {
        let mut indexes = self
            .indexes
            .lock()
            .map_err(|_| io::Error::other("File search cache is unavailable."))?;
        indexes.retain(|_, index| match index.get() {
            Some(Ok(index)) => index.created.elapsed() < INDEX_TTL,
            Some(Err(_)) => false,
            None => true,
        });
        if let Some(index) = indexes.get(&key) {
            return Ok(index.clone());
        }
        let index = Arc::new(IndexCell::new());
        if indexes.len() < MAX_CACHED_INDEXES {
            indexes.insert(key, index.clone());
        }
        Ok(index)
    }
}

/// Resolves file and skill completion paths against the explicit source and checkout.
pub(crate) fn search(context: &Context, request: &Value, method: &str) -> io::Result<Value> {
    let path = request["projectPath"]
        .as_str()
        .ok_or_else(|| invalid("Expected a project path."))?;
    if path.trim().is_empty() {
        return Ok(json!([]));
    }
    let mut selection = request.clone();
    if selection["workspaceId"].is_null() && selection["sourceId"].is_null() {
        let source = Source::select(&context.cache, None, &context.settings)?;
        selection["sourceId"] = json!(source.id);
    }
    let (root, source) = checkout(context, &selection)?;
    let _guard = source_guard(context, &source.id, false)?;
    let client = context.connect(Some(&source.id), false, false, false)?;
    let query = request["query"]
        .as_str()
        .ok_or_else(|| invalid("Expected a search query."))?;
    let limit = request["limit"]
        .as_i64()
        .unwrap_or(8)
        .clamp(1, MAX_FILES as i64) as usize;
    let root = root.as_str();
    let results = match method {
        "skills.search" => skills(&client, root, query, limit)?,
        "files.search" if request["searchMode"] == "filesystem" => {
            let key = json!([source.id, source.connection_key(), root]).to_string();
            let cached = context.file_indexes.get(key)?;
            let index = cached.get_or_init(|| {
                build_index(&client, root)
                    .map(|files| FileIndex {
                        created: Instant::now(),
                        files,
                    })
                    .map_err(|error| error.to_string())
            });
            let index = index
                .as_ref()
                .map_err(|error| io::Error::other(error.clone()))?;
            let query = query.trim().to_lowercase();
            ranked(&index.files, "relativePath", limit, |file| {
                file_score(file, &query)
            })
        }
        _ => indexed(&client, root, query, limit)?,
    };
    let (current_root, current_source) = checkout(context, &selection)?;
    if current_root != root || current_source.connection_key() != source.connection_key() {
        return Err(invalid("The workspace source changed during search."));
    }
    Ok(json!(results))
}

/// Preserves Codex ranking and uses the root inventory when the query is empty.
fn indexed(
    client: &Connected<'_>,
    root: &str,
    query: &str,
    limit: usize,
) -> io::Result<Vec<Value>> {
    if query.trim().is_empty() {
        let reply = client.call("opencodex/fs/readDirectory", json!({"path":root}))?;
        let mut files = directory_entries(&reply)?
            .iter()
            .filter_map(|entry| file_entry(client.paths, root, "", entry))
            .collect::<Vec<_>>();
        files.sort_by(|left, right| {
            (right["matchType"] == "directory")
                .cmp(&(left["matchType"] == "directory"))
                .then_with(|| name(left, "relativePath").cmp(name(right, "relativePath")))
        });
        files.truncate(limit);
        return Ok(files);
    }
    let reply = client.call(
        "opencodex/project/files/search",
        json!({"workingDirectory":root, "query":query}),
    )?;
    Ok(reply["files"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|file| searchable(name(file, "relativePath")) && searchable(name(file, "path")))
        .take(limit)
        .cloned()
        .collect())
}

/// Searches ignored files too and skips symbolic directories and VCS internals.
fn build_index(client: &Connected<'_>, root: &str) -> io::Result<Vec<Value>> {
    let mut pending = VecDeque::from([String::new()]);
    let mut scanned = 0;
    let mut files = Vec::new();
    while !pending.is_empty() && scanned < MAX_DIRECTORIES {
        let count = DIRECTORY_BATCH_SIZE
            .min(MAX_DIRECTORIES - scanned)
            .min(pending.len());
        let batch = pending.drain(..count).collect::<Vec<_>>();
        scanned += count;
        let directories = scan_directories(client, root, batch);
        let listings = client.call_batch(
            "opencodex/fs/readDirectory",
            directories
                .iter()
                .map(|directory| json!({"path":join(client.paths, root, directory)})),
        );
        for (directory, listing) in directories.iter().zip(listings) {
            let entries = match listing
                .as_ref()
                .map_err(|error| io::Error::other(error.to_string()))
                .and_then(directory_entries)
            {
                Ok(entries) => entries,
                Err(error) if directory.is_empty() => return Err(error),
                Err(_) => continue,
            };
            for entry in entries
                .iter()
                .filter_map(|entry| file_entry(client.paths, root, directory, entry))
            {
                if entry["matchType"] == "file" {
                    files.push(entry);
                    if files.len() == MAX_FILES {
                        return Ok(files);
                    }
                } else if name(&entry, "fileName") != "node_modules"
                    && scanned + pending.len() < MAX_DIRECTORIES
                {
                    pending.push_back(name(&entry, "relativePath").to_owned());
                }
            }
        }
    }
    Ok(files)
}

/// Confirms a batch of nested entries is still made of literal directories.
fn scan_directories(client: &Connected<'_>, root: &str, batch: Vec<String>) -> Vec<String> {
    if batch.first().is_some_and(String::is_empty) {
        return batch;
    }
    let metadata = client.call_batch(
        "opencodex/fs/getMetadata",
        batch
            .iter()
            .map(|directory| json!({"path":join(client.paths, root, directory)})),
    );
    batch
        .into_iter()
        .zip(metadata)
        .filter_map(|(directory, entry)| {
            let entry = entry.ok()?;
            (entry["isDirectory"] == true && entry["isSymlink"] == false).then_some(directory)
        })
        .collect()
}

/// Rejects paths that would escape a direct listing and preserves the source's separator.
fn file_entry(paths: SourcePaths, root: &str, directory: &str, entry: &Value) -> Option<Value> {
    let name = entry["fileName"].as_str()?;
    if matches!(name, "" | "." | "..") || name.contains(['/', '\\', '\0']) || !searchable(root) {
        return None;
    }
    if paths == SourcePaths::Host && cfg!(windows) && name.contains(':') {
        return None;
    }
    let relative = if directory.is_empty() {
        name.into()
    } else {
        format!("{directory}/{name}")
    };
    if !searchable(&relative) {
        return None;
    }
    let kind = if entry["isDirectory"] == true {
        "directory"
    } else if entry["isFile"] == true {
        "file"
    } else {
        return None;
    };
    Some(json!({"root":root,"path":join(paths, root, &relative),
        "relativePath":relative,"fileName":name,"matchType":kind}))
}

/// Appends a validated relative path without interpreting a remote path on the host.
fn join(paths: SourcePaths, root: &str, relative: &str) -> String {
    if relative.is_empty() {
        return root.to_owned();
    }
    if paths == SourcePaths::Host && root.contains('\\') && !root.contains('/') {
        format!(
            "{}\\{}",
            root.trim_end_matches('\\'),
            relative.replace('/', "\\")
        )
    } else {
        crate::source_paths::join_posix(root, relative)
    }
}

/// Requires the source to have returned a complete directory inventory.
fn directory_entries(reply: &Value) -> io::Result<&[Value]> {
    reply["entries"]
        .as_array()
        .map(Vec::as_slice)
        .ok_or_else(|| invalid("Could not read the project directory inventory."))
}

/// Keeps file references outside repository administration directories.
fn searchable(path: &str) -> bool {
    !path
        .split(['/', '\\'])
        .any(|segment| matches!(segment, ".git" | ".hg" | ".svn"))
}

/// Uses Codex enablement and descriptions for composer skill completion.
fn skills(client: &Connected<'_>, root: &str, query: &str, limit: usize) -> io::Result<Vec<Value>> {
    let reply = client.call(
        "opencodex/project/skills/list",
        json!({"workingDirectory":root}),
    )?;
    let skills = reply["skills"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let query = query.trim().to_lowercase();
    Ok(ranked(skills, "name", limit, |skill| {
        [name(skill, "name"), name(skill, "displayName")]
            .into_iter()
            .map(|candidate| skill_score(&candidate.to_lowercase(), &query))
            .max()
            .unwrap_or(-1)
    }))
}

/// Ranks exact, prefix, substring, and subsequence matches in decreasing order.
fn skill_score(candidate: &str, query: &str) -> i32 {
    if query.is_empty() {
        1
    } else if candidate == query {
        100
    } else if candidate.starts_with(query) {
        80
    } else if candidate.contains(query) {
        60
    } else if fuzzy(candidate, query) {
        30
    } else {
        -1
    }
}

/// Prefers matches on the full relative path or the file's own name.
fn file_score(file: &Value, query: &str) -> i32 {
    let path = name(file, "relativePath").to_lowercase();
    let file_name = name(file, "fileName").to_lowercase();
    if query.is_empty() {
        1
    } else if path == query {
        100
    } else if file_name == query {
        95
    } else if file_name.starts_with(query) {
        80
    } else if path.starts_with(query) {
        75
    } else if file_name.contains(query) {
        60
    } else if path.contains(query) {
        55
    } else if fuzzy(&path, query) {
        30
    } else {
        -1
    }
}

/// Matches the complete query in order, even across a path separator.
fn fuzzy(candidate: &str, query: &str) -> bool {
    let mut characters = candidate.chars();
    query
        .chars()
        .all(|wanted| characters.any(|character| character == wanted))
}

/// Projects the limited result page with stable ordering for equal scores.
fn ranked(values: &[Value], tie: &str, limit: usize, score: impl Fn(&Value) -> i32) -> Vec<Value> {
    let mut results = values
        .iter()
        .map(|value| (score(value), value))
        .filter(|(score, _)| *score >= 0)
        .collect::<Vec<_>>();
    results.sort_by(|(left, lhs), (right, rhs)| {
        right
            .cmp(left)
            .then_with(|| name(lhs, tie).cmp(name(rhs, tie)))
    });
    results
        .into_iter()
        .take(limit)
        .map(|(_, value)| value.clone())
        .collect()
}

/// Reads a textual search result field safely from the source projection.
fn name<'a>(value: &'a Value, field: &str) -> &'a str {
    value[field].as_str().unwrap_or_default()
}
