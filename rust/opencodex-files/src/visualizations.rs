use std::path::Path;

use serde_json::{Value, json};
use uuid::Uuid;

use crate::access::{Tree, equal};
use crate::paths::lexical_absolute;
use crate::{Failure, FileResult, contents, required};

/// Resolves only a regular HTML file in the selected Codex thread's artifact directory.
pub(super) fn resolve(request: &Value) -> FileResult<Value> {
    let home = Path::new(required(request, "codexHome")?);
    let date = required(request, "date")?;
    if !date.split('/').map(str::len).eq([4, 2, 2])
        || !date
            .bytes()
            .all(|byte| byte == b'/' || byte.is_ascii_digit())
    {
        return Err(invalid_path());
    }
    let thread_id = Uuid::parse_str(required(request, "threadId")?)
        .ok()
        .filter(|id| id.get_version_num() == 7 && id.get_variant() == uuid::Variant::RFC4122)
        .ok_or_else(invalid_path)?;
    let folder = format!("visualizations/{date}/{thread_id}");
    let tree = Tree::new(home, Vec::new())?;
    let reference = Path::new(required(request, "path")?);
    let name = artifact_name(reference, &home.join(&folder), &tree.root.join(&folder))?;
    let relative = format!("{folder}/{name}");
    let file = tree.resolve(&relative, false)?;
    if !equal(&tree.root.join(&relative), &file.path) {
        return Err(Failure::new(
            "accessDenied",
            "The visualization path changed or points outside its thread directory.",
        ));
    }
    if !file.metadata.is_file() {
        return Err(Failure::new(
            "notFound",
            "The visualization is not a regular file.",
        ));
    }
    let path = lexical_absolute(&file.path)?;
    let result = if request["includeContent"] == true {
        json!({"path": path, "content": contents::visualization_text(&file.path)?})
    } else {
        json!({"path": path})
    };
    tree.verify_root()?;
    Ok(result)
}

/// Accepts a leaf name or an absolute path in the very same thread directory.
fn artifact_name<'a>(reference: &'a Path, folder: &Path, canonical: &Path) -> FileResult<&'a str> {
    let name = if reference.is_absolute() {
        let parent = reference.parent().ok_or_else(invalid_path)?;
        if !equal(parent, folder) && !equal(parent, canonical) {
            return Err(invalid_path());
        }
        reference.file_name().and_then(|name| name.to_str())
    } else {
        reference.to_str()
    }
    .filter(|name| !name.contains(['/', '\\', ':']) && !name.chars().any(char::is_control))
    .ok_or_else(invalid_path)?;
    if !Path::new(name)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("html"))
    {
        return Err(invalid_path());
    }
    Ok(name)
}

/// Reports an invalid artifact identity without opening an unrelated path.
fn invalid_path() -> Failure {
    Failure::new("invalidPath", "Expected a Codex thread HTML visualization.")
}
