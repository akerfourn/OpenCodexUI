use std::fmt::Write as _;
use std::io;
use std::path::Path;

use serde_json::{Value, json};

use crate::application_wire::invalid;
use crate::native_runtime::Connected;
use crate::source_paths::{SourcePaths, join_posix};

/// Checks a usable directory where the connection actually runs.
pub(crate) fn require_directory(source: &Connected<'_>, path: &str) -> io::Result<()> {
    source.paths.validate(path)?;
    let is_directory = match source.paths {
        SourcePaths::Host => Path::new(path).is_dir(),
        SourcePaths::Posix | SourcePaths::Custom => metadata(source, path)?["isDirectory"] == true,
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
    let mut ancestor = source.paths.normalize(path)?;
    loop {
        require_literal_metadata(&metadata(source, &ancestor)?, "isDirectory")?;
        let Some(parent) = source.paths.parent(&ancestor)? else {
            return Ok(());
        };
        ancestor = parent;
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

/// Checks the entire literal directory listing before it can establish absence of an entry.
pub(crate) fn directory_names(source: &Connected<'_>, path: &str) -> io::Result<Vec<String>> {
    literal_directory(source, path)?;
    let reply = source.call("opencodex/fs/readDirectory", json!({"path":path}))?;
    let entries = reply["entries"]
        .as_array()
        .ok_or_else(|| invalid("Could not verify the remote directory inventory."))?;
    entries
        .iter()
        .map(|entry| {
            entry["fileName"]
                .as_str()
                .filter(|file| {
                    !matches!(*file, "" | "." | "..")
                        && !file.contains(['/', '\0'])
                        && (!source.paths.is_windows(path) || !file.contains('\\'))
                })
                .map(str::to_owned)
                .ok_or_else(|| invalid("Remote directory inventory contains an invalid entry."))
        })
        .collect()
}

/// Creates one directory on the owning source and accepts a concurrent creation of that directory.
pub(crate) fn ensure_remote_directory(source: &Connected<'_>, path: &str) -> io::Result<()> {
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
    ensure_remote_directory(source, &directory)?;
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

/// Rebinds only the exact managed configuration that was verified at the prior worktree path.
pub(crate) fn replace_posix_config(
    source: &Connected<'_>,
    root: &str,
    expected: &str,
    updated: &str,
) -> io::Result<()> {
    let directory = join_posix(root, ".codex");
    literal_directory(source, &directory)?;
    let path = join_posix(&directory, "config.toml");
    require_literal_metadata(&metadata(source, &path)?, "isFile")?;
    let script = r#"
set -eu
file=$1 expected=$2 updated=$3
matches() { [ -f "$file" ] && [ ! -L "$file" ] && printf '%b' "$expected" | cmp -s - "$file"; }
matches
umask 077
temporary=$(mktemp "${file%/*}/.opencodex-rebind.XXXXXXXX")
trap 'rm -f "$temporary"' EXIT
printf '%b' "$updated" > "$temporary"
matches
mv -f "$temporary" "$file"
"#;
    let expected = literal_bytes(expected);
    let updated = literal_bytes(updated);
    let result = source.process(
        root,
        &[
            "sh",
            "-c",
            script,
            "opencodex-rebind",
            &path,
            &expected,
            &updated,
        ],
        10_000,
    )?;
    if result["exitCode"] != 0 {
        return Err(invalid(
            "The managed remote workspace configuration changed or could not be rebound.",
        ));
    }
    require_literal_metadata(&metadata(source, &path)?, "isFile")
}

/// Encodes UTF-8 bytes for POSIX printf without carrying multiline data in process arguments.
fn literal_bytes(text: &str) -> String {
    let mut encoded = String::new();
    for byte in text.bytes() {
        write!(&mut encoded, "\\0{byte:03o}").expect("writing to a String cannot fail");
    }
    encoded
}
