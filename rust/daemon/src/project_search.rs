use codex_rpc::CallAdaptation;
use serde_json::{Value, json};

/// Uses Codex's indexed search for the selected source directory.
pub(crate) fn search_files(params: Option<&Value>) -> CallAdaptation {
    let Some(directory) = working_directory(params) else {
        return invalid_search("File search requires a working directory.");
    };
    let Some(query) = params.and_then(|value| value["query"].as_str()) else {
        return invalid_search("File search requires a query.");
    };
    CallAdaptation::Translate {
        method: "fuzzyFileSearch",
        params: Some(json!({ "query": query, "roots": [directory], "cancellationToken": null })),
        map_result: Some(Box::new(file_results)),
    }
}

/// Reads enabled skills scoped to the selected source directory.
pub(crate) fn list_skills(params: Option<&Value>) -> CallAdaptation {
    let Some(directory) = working_directory(params) else {
        return invalid_search("Skill listing requires a working directory.");
    };
    CallAdaptation::Translate {
        method: "skills/list",
        params: Some(json!({ "cwds": [directory], "forceReload": false })),
        map_result: Some(Box::new(skill_results)),
    }
}

/// Keeps the source path intact for the provider.
fn working_directory(params: Option<&Value>) -> Option<&str> {
    params?["workingDirectory"]
        .as_str()
        .filter(|path| !path.is_empty())
}

/// Rejects malformed source queries without reaching Codex.
fn invalid_search(message: &str) -> CallAdaptation {
    CallAdaptation::Reject(json!({ "code": -32602, "message": message }))
}

/// Projects indexed files in the provider's ranking order.
fn file_results(response: Value) -> Value {
    let files = response["files"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(file_result)
        .collect::<Vec<_>>();
    json!({ "files": files })
}

/// Preserves the source path and normalizes separators only for display.
fn file_result(value: &Value) -> Option<Value> {
    if value["match_type"] != "file" {
        return None;
    }
    let root = value["root"].as_str()?;
    let path = value["path"].as_str()?;
    let file_name = value["file_name"].as_str()?;
    let display_root = root.replace('\\', "/");
    let prefix = format!("{}/", display_root.trim_end_matches('/'));
    let display_path = path.replace('\\', "/");
    let relative = display_path
        .strip_prefix(&prefix)
        .unwrap_or_else(|| display_path.trim_start_matches('/'));
    Some(json!({
        "root": root, "path": path, "relativePath": relative, "fileName": file_name, "matchType": "file"
    }))
}

/// Flattens per-directory lists and skips disabled skills.
fn skill_results(response: Value) -> Value {
    let skills = response["data"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|entry| entry["skills"].as_array().into_iter().flatten())
        .filter_map(skill_result)
        .collect::<Vec<_>>();
    json!({ "skills": skills })
}

/// Reads current display metadata and falls back to legacy skill descriptions.
fn skill_result(value: &Value) -> Option<Value> {
    if value["enabled"].as_bool() != Some(true) {
        return None;
    }
    let name = value["name"].as_str()?;
    let interface = &value["interface"];
    Some(json!({
        "name": name, "displayName": interface["displayName"].as_str().unwrap_or(name),
        "description": value["description"].as_str()?,
        "shortDescription": interface["shortDescription"].as_str().or_else(|| value["shortDescription"].as_str()),
        "path": value["path"].as_str()?, "scope": value["scope"].as_str()?
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_indexed_search_should_keep_source_paths_when_separators_are_mixed() {
        let query = json!({ "workingDirectory": r"D:\project", "query": "probe" });
        let CallAdaptation::Translate {
            method,
            params,
            map_result: Some(map_result),
        } = search_files(Some(&query))
        else {
            panic!("expected an indexed file search");
        };
        assert_eq!(method, "fuzzyFileSearch");
        assert_eq!(
            params,
            Some(json!({ "query": "probe", "roots": [r"D:\project"], "cancellationToken": null }))
        );

        let result = map_result(json!({ "files": [
            { "root": r"D:\project", "path": r"D:\project/src/probe.txt", "file_name": "probe.txt", "match_type": "file" },
            { "root": r"D:\project", "path": r"D:\project\probe", "file_name": "probe", "match_type": "directory" }
        ] }));
        assert_eq!(
            result,
            json!({ "files": [{
            "root": r"D:\project", "path": r"D:\project/src/probe.txt",
            "fileName": "probe.txt", "relativePath": "src/probe.txt", "matchType": "file"
        }] })
        );
    }

    #[test]
    fn test_skill_list_should_flatten_enabled_entries_and_preserve_metadata_fallbacks() {
        let query = json!({ "workingDirectory": "/source" });
        let CallAdaptation::Translate {
            method,
            params,
            map_result: Some(map_result),
        } = list_skills(Some(&query))
        else {
            panic!("expected a project skill list");
        };
        assert_eq!(method, "skills/list");
        assert_eq!(
            params,
            Some(json!({ "cwds": ["/source"], "forceReload": false }))
        );

        let result = map_result(json!({ "data": [
            { "skills": [
                { "name": "legacy", "description": "Legacy skill", "shortDescription": "Legacy",
                  "path": "/legacy/SKILL.md", "scope": "user", "enabled": true },
                { "name": "disabled", "enabled": false }
            ] },
            { "skills": [
                { "name": "current", "description": "Current skill", "shortDescription": "Legacy",
                  "interface": { "displayName": "Current", "shortDescription": "Interface" },
                  "path": "/current/SKILL.md", "scope": "repo", "enabled": true }
            ] }
        ] }));
        assert_eq!(
            result,
            json!({ "skills": [
            { "name": "legacy", "displayName": "legacy", "description": "Legacy skill",
              "shortDescription": "Legacy", "path": "/legacy/SKILL.md", "scope": "user" },
            { "name": "current", "displayName": "Current", "description": "Current skill",
              "shortDescription": "Interface", "path": "/current/SKILL.md", "scope": "repo" }
        ] })
        );
    }
}
