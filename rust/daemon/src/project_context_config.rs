use std::fmt::Write as _;
use std::io;
use std::ops::Range;
use std::path::Path;

use serde_json::{Value, json};
use toml_edit::{Document, Item};

use crate::application_wire::invalid;
use crate::source_paths::{SourcePaths, normalize_posix};

const DEFAULT_BEGIN: &str = "# BEGIN OpenCodexUI managed default permissions";
const DEFAULT_END: &str = "# END OpenCodexUI managed default permissions";
const CONTEXT_BEGIN: &str = "# BEGIN OpenCodexUI managed context permissions";
const CONTEXT_END: &str = "# END OpenCodexUI managed context permissions";
const DESCRIPTION: &str = "OpenCodexUI project context.";
pub(crate) const DEFAULT_PROFILE: &str = "opencodex-context";

/// Resolves the preferred profile name in a normal project.
pub(crate) fn profile_id(context: &Value) -> &str {
    context["permissionsProfileId"]
        .as_str()
        .filter(|id| !id.is_empty())
        .unwrap_or(DEFAULT_PROFILE)
}

/// Indicates that the stored context must be applied before Codex can use the project.
pub(crate) fn has_constraints(context: &Value) -> bool {
    matches!(context["accessScope"].as_str(), Some("local" | "global"))
        || context["folders"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|folder| folder["enabled"] == true)
}

/// Reads the local default profile name from the syntax that owns it.
pub(crate) fn selected_profile(config: &str) -> io::Result<Option<String>> {
    Ok(parse(config)?
        .get("default_permissions")
        .and_then(Item::as_str)
        .map(str::to_owned))
}

/// Keeps the effective permissions and their TOML ordering together.
pub(crate) struct Profile {
    rules: Vec<(String, &'static str)>,
    isolated: bool,
    pub writable: Vec<String>,
}

impl Profile {
    /// Builds the source-local policy from persisted settings without changing Codex state.
    pub fn from_preferences(
        paths: SourcePaths,
        root: &str,
        context: &Value,
        isolated: bool,
        excluded: &[&str],
    ) -> io::Result<Self> {
        require_path(paths, root)?;
        let scope = context["accessScope"].as_str().unwrap_or("inherit");
        let folders = folders(paths, root, context, isolated, excluded)?;
        let mut rules = Vec::new();
        let special = match (scope, isolated) {
            ("local", _) => vec![
                (":root", "deny"),
                (":minimal", "read"),
                (":tmpdir", "write"),
                (":slash_tmp", "write"),
            ],
            ("global", _) => vec![(":root", "read")],
            (_, true) => vec![(":tmpdir", "read"), (":slash_tmp", "read")],
            _ => Vec::new(),
        };
        rules.extend(
            special
                .into_iter()
                .map(|(key, value)| (key.to_owned(), value)),
        );
        for folder in &folders {
            rules.push((folder.path.clone(), folder.access));
            if folder.access == "deny" && folder.recursive {
                rules.push((glob(paths, &folder.path, "**"), "deny"));
            }
        }
        for folder in &folders {
            if folder.access != "deny" || folder.recursive {
                rules.push((glob(paths, &folder.path, "**/*.env"), folder.env));
            }
        }
        let writable = folders
            .into_iter()
            .filter(|folder| folder.access == "write")
            .map(|folder| folder.path)
            .collect();
        Ok(Self {
            rules,
            isolated,
            writable,
        })
    }

    /// Returns the complete profile Codex must report for the requested root.
    pub fn value(&self, path: &str) -> Value {
        let filesystem: serde_json::Map<String, Value> = self
            .rules
            .iter()
            .map(|(key, value)| (key.clone(), json!(value)))
            .collect();
        let mut profile = json!({"description":DESCRIPTION,"extends":":workspace",
            "workspace_roots":{(path):true},"filesystem":filesystem});
        if self.isolated {
            profile["network"] = json!({"enabled":false});
        }
        profile
    }

    /// Renders the managed blocks around the preserved contents of an existing document.
    pub fn replace(&self, current: &str, id: &str, path: &str) -> io::Result<String> {
        let remaining = strip_managed(current)?;
        let document = parse(&remaining)?;
        if document.get("default_permissions").is_some() {
            return Err(invalid(
                "Codex default_permissions already exists outside OpenCodexUI managed block.",
            ));
        }
        if document
            .get("permissions")
            .and_then(|permissions| permissions.get(id))
            .is_some()
        {
            return Err(invalid(
                "The Codex permissions profile already exists outside the OpenCodexUI managed block.",
            ));
        }
        let default = format!(
            "{DEFAULT_BEGIN}\ndefault_permissions = {}\n{DEFAULT_END}",
            json!(id)
        );
        let context = self.render(id, path);
        let split = document
            .iter()
            .filter_map(|(_, item)| first_table(item))
            .min()
            .map_or(remaining.len(), |start| {
                remaining[..start].rfind('\n').map_or(0, |line| line + 1)
            });
        let before = remaining[..split].trim_end();
        let after = remaining[split..].trim();
        let result = [before, &default, after, &context]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n");
        parse(&result)?;
        Ok(result)
    }

    /// Renders a generated profile with literal keys and no changes to source approval settings.
    fn render(&self, id: &str, path: &str) -> String {
        let key = if id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            id.to_owned()
        } else {
            json!(id).to_string()
        };
        let mut block = format!(
            "{CONTEXT_BEGIN}\n[permissions.{key}]\ndescription = {}\nextends = \":workspace\"\n",
            json!(DESCRIPTION)
        );
        writeln!(
            block,
            "\n[permissions.{key}.workspace_roots]\n{} = true\n\n[permissions.{key}.filesystem]",
            json!(path)
        )
        .expect("write to string");
        for (path, access) in &self.rules {
            writeln!(block, "{} = \"{access}\"", json!(path)).expect("write to string");
        }
        if self.isolated {
            writeln!(block, "\n[permissions.{key}.network]\nenabled = false")
                .expect("write to string");
        }
        writeln!(block, "{CONTEXT_END}").expect("write to string");
        block
    }
}

struct Folder {
    path: String,
    access: &'static str,
    env: &'static str,
    recursive: bool,
}

/// Normalizes explicit folders and prevents an isolated profile from reaching a previous checkout.
fn folders(
    paths: SourcePaths,
    root: &str,
    context: &Value,
    isolated: bool,
    excluded: &[&str],
) -> io::Result<Vec<Folder>> {
    let mut folders: Vec<Folder> = Vec::new();
    for folder in context["folders"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|folder| folder["enabled"] == true)
    {
        let path = folder["path"]
            .as_str()
            .ok_or_else(|| invalid("Expected an absolute context folder."))?;
        let path = require_path(paths, path)?;
        let root_contains = paths.contains(root, &path)?;
        let path_contains = paths.contains(&path, root)?;
        if isolated {
            if root_contains || path_contains {
                return Err(invalid("Shared context overlaps the isolated workspace."));
            }
            for other in excluded {
                if paths.contains(&path, other)? || paths.contains(other, &path)? {
                    return Err(invalid(
                        "Shared context overlaps another workspace and would change its isolation.",
                    ));
                }
            }
        } else if root_contains && path_contains {
            continue;
        }
        let access = match folder["permission"].as_str() {
            Some("deny") => "deny",
            Some("write") => "write",
            _ => "read",
        };
        let env = match (access, folder["envFilePermission"].as_str()) {
            ("read" | "write", Some("read")) => "read",
            ("write", Some("write")) => "write",
            _ => "deny",
        };
        let previous = folders.iter().find(|folder| {
            paths.contains(&folder.path, &path).is_ok_and(|value| value)
                && paths.contains(&path, &folder.path).is_ok_and(|value| value)
        });
        if let Some(previous) = previous {
            if isolated && (previous.access != access || previous.env != env) {
                return Err(invalid(
                    "Conflicting permissions for the same shared folder.",
                ));
            }
            continue;
        }
        let recursive = context["accessScope"] != "local" || root_contains || path_contains;
        folders.push(Folder {
            path,
            access,
            env,
            recursive,
        });
    }
    if isolated {
        folders.sort_by(|left, right| left.path.encode_utf16().cmp(right.path.encode_utf16()));
    }
    Ok(folders)
}

/// Allows literal source paths as policy inputs and reserves glob syntax for generated rules.
fn require_path(paths: SourcePaths, value: &str) -> io::Result<String> {
    if value.contains(['\n', '\r', '\0', '*', '?', '[', ']', '{', '}']) {
        return Err(invalid(
            "Project context requires literal absolute source paths.",
        ));
    }
    match paths {
        SourcePaths::Host => crate::native_git_worktrees::lexical_absolute(Path::new(value)),
        SourcePaths::Posix => normalize_posix(value),
    }
}

/// Generates the rule suffix using the selected source's path separator.
fn glob(paths: SourcePaths, root: &str, pattern: &str) -> String {
    if cfg!(windows) && paths == SourcePaths::Host {
        format!(
            "{}\\{}",
            root.trim_end_matches('\\'),
            pattern.replace('/', "\\")
        )
    } else {
        crate::source_paths::join_posix(root, pattern)
    }
}

/// Removes only complete, unambiguous managed blocks that own the parsed document entries.
fn strip_managed(config: &str) -> io::Result<String> {
    let document = parse(config)?;
    let default = block(config, DEFAULT_BEGIN, DEFAULT_END)?;
    if let Some(range) = &default {
        let inner = parse(&config[range.clone()])?;
        if inner.iter().count() != 1
            || inner
                .get("default_permissions")
                .and_then(Item::as_str)
                .is_none()
            || !document
                .get("default_permissions")
                .and_then(Item::span)
                .is_some_and(|span| range.contains(&span.start))
        {
            return Err(invalid(
                "The managed default permissions block contains unexpected TOML.",
            ));
        }
    }
    let context = block(config, CONTEXT_BEGIN, CONTEXT_END)?;
    if let Some(range) = &context {
        let inner = parse(&config[range.clone()])?;
        let profiles = inner.get("permissions").and_then(Item::as_table);
        let profile_id = profiles
            .and_then(|table| (table.len() == 1).then(|| table.iter().next()).flatten())
            .map(|(id, _)| id);
        let owned = profile_id
            .and_then(|id| document.get("permissions")?.get(id))
            .and_then(Item::span)
            .is_some_and(|span| range.contains(&span.start));
        if inner.iter().count() != 1 || !owned {
            return Err(invalid(
                "The managed context permissions block contains unexpected TOML.",
            ));
        }
    }
    let mut ranges: Vec<_> = default.into_iter().chain(context).collect();
    ranges.sort_by_key(|range| range.start);
    if ranges.windows(2).any(|pair| pair[0].end > pair[1].start) {
        return Err(invalid("OpenCodexUI permission blocks overlap."));
    }
    let mut result = config.to_owned();
    for range in ranges.into_iter().rev() {
        result.replace_range(range, "");
    }
    Ok(result)
}

/// Finds an exact pair of standalone marker lines.
fn block(config: &str, begin: &str, end: &str) -> io::Result<Option<Range<usize>>> {
    let mut start = None;
    let mut range = None;
    let mut offset = 0;
    for line in config.split_inclusive('\n') {
        if line.trim() == begin && start.replace(offset).is_some() {
            return Err(invalid(
                "Multiple OpenCodexUI permission blocks were found.",
            ));
        }
        if line.trim() == end {
            let begin =
                start.ok_or_else(|| invalid("An OpenCodexUI permission marker has no start."))?;
            if range.replace(begin..offset + line.len()).is_some() {
                return Err(invalid(
                    "Multiple OpenCodexUI permission blocks were found.",
                ));
            }
        }
        offset += line.len();
    }
    if start.is_some() && range.is_none() {
        return Err(invalid("An OpenCodexUI permission block is incomplete."));
    }
    Ok(range)
}

/// Reads TOML without exposing file contents in configuration errors.
fn parse(config: &str) -> io::Result<Document<&str>> {
    Document::parse(config)
        .map_err(|_| invalid("The project Codex configuration is not valid TOML."))
}

/// Finds the first explicit table while keeping bracketed strings and dotted keys intact.
fn first_table(item: &Item) -> Option<usize> {
    if let Some(table) = item.as_table() {
        return table
            .iter()
            .filter_map(|(_, item)| first_table(item))
            .chain(
                table
                    .span()
                    .filter(|_| !table.is_implicit())
                    .map(|range| range.start),
            )
            .min();
    }
    item.as_array_of_tables()?
        .iter()
        .filter_map(|table| table.span().map(|range| range.start))
        .min()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_context_profile_should_keep_handwritten_toml_and_replace_only_managed_permissions() {
        let profile = Profile::from_preferences(SourcePaths::Posix, "/work", &json!({
            "accessScope":"local","folders":[{"path":"/shared","permission":"read","envFilePermission":"write","enabled":true}]
        }), false, &[]).unwrap();
        let original = "model = \"fixture\"\n\n[features]\n# keep this\nfoo = true\n";
        let generated = profile
            .replace(original, "profile.with.dot", "/work")
            .unwrap();
        assert!(generated.contains("[features]\n# keep this\nfoo = true"));
        assert_eq!(
            parse(&generated).unwrap()["default_permissions"].as_str(),
            Some("profile.with.dot")
        );
        assert_eq!(
            profile.value("/work")["filesystem"]["/shared/**/*.env"],
            "deny"
        );
        let second = profile.replace(&generated, "next", "/work").unwrap();
        assert!(!second.contains("profile.with.dot"));
        assert_eq!(profile.replace(&second, "next", "/work").unwrap(), second);
    }

    #[test]
    fn test_context_profile_should_refuse_unmanaged_and_overlapping_rules() {
        let profile =
            Profile::from_preferences(SourcePaths::Posix, "/work", &Value::Null, true, &[])
                .unwrap();
        assert!(
            profile
                .replace("default_permissions = \":workspace\"\n", "managed", "/work")
                .is_err()
        );
        assert!(
            profile
                .replace("[permissions.\"my.id\"]\ncustom = true\n", "my.id", "/work")
                .is_err()
        );
        let prefs =
            json!({"folders":[{"path":"/project/shared","permission":"write","enabled":true}]});
        assert!(
            Profile::from_preferences(SourcePaths::Posix, "/work", &prefs, true, &["/project"])
                .is_err()
        );
    }
}
