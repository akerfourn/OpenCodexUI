use std::io;
use std::path::Path;

use serde_json::{Value, json};

use crate::application_wire::invalid;
use crate::native_runtime::Connected;
use crate::source_paths::{SourcePaths, join_posix, normalize_posix};

/// Checks a usable directory where the connection actually runs.
pub(crate) fn require_directory(source: &Connected<'_>, path: &str) -> io::Result<()> {
    source.paths.validate(path)?;
    let is_directory = match source.paths {
        SourcePaths::Host => Path::new(path).is_dir(),
        SourcePaths::Posix => metadata(source, path)?["isDirectory"] == true,
    };
    if !is_directory {
        return Err(invalid(
            "The project workspace directory is unavailable on its Codex source.",
        ));
    }
    Ok(())
}

/// Requires each directory in a managed path to resolve without symbolic links.
pub(crate) fn literal_directory(source: &Connected<'_>, path: &str) -> io::Result<()> {
    if source.paths == SourcePaths::Host {
        return crate::native_git_worktrees::literal_directory(Path::new(path));
    }
    let path = normalize_posix(path)?;
    let mut ancestor = path.as_str();
    loop {
        require_literal_metadata(&metadata(source, ancestor)?, "isDirectory")?;
        if ancestor == "/" {
            return Ok(());
        }
        let parent = ancestor.rsplit_once('/').map_or("", |(parent, _)| parent);
        ancestor = if parent.is_empty() { "/" } else { parent };
    }
}

/// Uses Codex file metadata without opening the path on the machine running the daemon.
pub(crate) fn metadata(source: &Connected<'_>, path: &str) -> io::Result<Value> {
    source.paths.validate(path)?;
    source.call("opencodex/fs/getMetadata", json!({"path":path}))
}

/// Verifies a direct entry before an operation that needs a literal file or directory.
pub(crate) fn require_literal_metadata(entry: &Value, flag: &str) -> io::Result<()> {
    if entry[flag] != true || entry["isSymlink"] != false {
        return Err(invalid(
            "Expected a literal entry without symbolic links on the Codex source.",
        ));
    }
    Ok(())
}

/// Creates one directory on the owning source and accepts a concurrent creation of that directory.
pub(crate) fn ensure_posix_directory(source: &Connected<'_>, path: &str) -> io::Result<()> {
    source.paths.validate(path)?;
    if let Ok(entry) = metadata(source, path) {
        return require_literal_metadata(&entry, "isDirectory");
    }
    let creation = source.call(
        "opencodex/fs/createDirectory",
        json!({"path":path,"recursive":false}),
    );
    match metadata(source, path) {
        Ok(entry) => require_literal_metadata(&entry, "isDirectory"),
        Err(error) => creation.and(Err(error)),
    }
}

/// Writes a new worktree config exclusively on its source, even if another instance races creation.
pub(crate) fn write_posix_config(
    source: &Connected<'_>,
    root: &str,
    contents: &str,
) -> io::Result<()> {
    literal_directory(source, root)?;
    let directory = join_posix(root, ".codex");
    ensure_posix_directory(source, &directory)?;
    let path = join_posix(&directory, "config.toml");
    let script = r#"umask 077; set -C; [ ! -e "$2" ] && [ ! -L "$2" ] && printf '%s' "$1" > "$2""#;
    let result = source.process(
        root,
        &["sh", "-c", script, "opencodex", contents, &path],
        10_000,
    )?;
    if result["exitCode"] != 0 {
        return Err(invalid(
            "The remote workspace configuration already exists or could not be created.",
        ));
    }
    require_literal_metadata(&metadata(source, &path)?, "isFile")
}
