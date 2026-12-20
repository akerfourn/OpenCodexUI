use std::io;
use std::{fs, path::Path};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::json;

use crate::application_wire::invalid;
use crate::json_file::JsonFile;
use crate::native_git_worktrees::{literal_directory, literal_file};
use crate::native_runtime::Connected;
use crate::source_files;
use crate::source_paths::SourcePaths;

/// Reads a literal configuration in the owning filesystem and distinguishes absence from errors.
pub(crate) fn read(client: &Connected<'_>, root: &str) -> io::Result<Option<String>> {
    if client.paths == SourcePaths::Host {
        return read_local(root);
    }
    let directory = client.paths.join(root, ".codex");
    if !has_entry(client, root, ".codex")? || !has_entry(client, &directory, "config.toml")? {
        return Ok(None);
    }
    let file = client.paths.join(&directory, "config.toml");
    source_files::require_literal_metadata(&source_files::metadata(client, &file)?, "isFile")?;
    let contents = client.call("opencodex/fs/readFile", json!({"path":file}))?;
    let data = contents["dataBase64"]
        .as_str()
        .ok_or_else(|| invalid("Codex did not return the project configuration bytes."))?;
    let bytes = STANDARD.decode(data).map_err(io::Error::other)?;
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|_| invalid("Expected UTF-8 Codex project configuration."))
}

/// Detects the config entry with the case rules of the source's filesystem.
fn has_entry(client: &Connected<'_>, directory: &str, name: &str) -> io::Result<bool> {
    let windows = client.paths.is_windows(directory);
    Ok(source_files::directory_names(client, directory)?
        .iter()
        .any(|entry| entry == name || (windows && entry.eq_ignore_ascii_case(name))))
}

/// Checks literal local entries before opening their contents or treating them as absent.
fn read_local(root: &str) -> io::Result<Option<String>> {
    literal_directory(Path::new(root))?;
    let directory = Path::new(root).join(".codex");
    let file = directory.join("config.toml");
    match literal_directory(&directory).and_then(|()| literal_file(&file)) {
        Ok(true) => fs::read_to_string(file).map(Some),
        Ok(false) => Err(invalid(
            "Expected a literal Codex project configuration file.",
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Publishes complete configuration bytes only if the expected predecessor is still present.
pub(crate) fn write(
    client: &Connected<'_>,
    root: &str,
    before: Option<&str>,
    contents: &str,
) -> io::Result<()> {
    if client.paths != SourcePaths::Host {
        if client.paths.is_windows(root) {
            return write_windows(client, root, before, contents);
        }
        if let Some(before) = before {
            return source_files::replace_posix_config(client, root, before, contents);
        }
        return source_files::write_posix_config(client, root, contents);
    }
    let directory = Path::new(root).join(".codex");
    match fs::create_dir(&directory) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    literal_directory(&directory)?;
    JsonFile::new(&directory, "config.toml").write_text_checked(contents, before.is_some(), || {
        if read_local(root)?.as_deref() != before {
            return Err(invalid(
                "The Codex project configuration changed before it could be saved.",
            ));
        }
        Ok(())
    })
}

/// Stages complete bytes and compares the predecessor in the Windows source process.
fn write_windows(
    client: &Connected<'_>,
    root: &str,
    before: Option<&str>,
    contents: &str,
) -> io::Result<()> {
    let directory = client.paths.join(root, ".codex");
    source_files::literal_directory(client, root)?;
    source_files::ensure_remote_directory(client, &directory)?;
    let file = client.paths.join(&directory, "config.toml");
    let input = json!({
        "path": file,
        "before": before.map(|previous| STANDARD.encode(previous)),
        "contents": STANDARD.encode(contents)
    });
    let script = r#"
$ErrorActionPreference = 'Stop'
$encoding = [Text.Encoding]::UTF8
$update = $encoding.GetString([Convert]::FromBase64String([Console]::In.ReadToEnd())) | ConvertFrom-Json
$file = $update.path
$directory = [IO.Path]::GetDirectoryName($file)
$attributes = [IO.File]::GetAttributes($directory)
if (($attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) { exit 1 }
$temporary = [IO.Path]::Combine($directory, '.opencodex-' + [Guid]::NewGuid().ToString() + '.tmp')
$bytes = [Convert]::FromBase64String($update.contents)
$stream = [IO.File]::Open($temporary, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write)
try {
    try {
        $stream.Write($bytes, 0, $bytes.Length)
        $stream.Flush($true)
    } finally { $stream.Dispose() }
    if ($null -eq $update.before) {
        [IO.File]::Move($temporary, $file)
    } else {
        $attributes = [IO.File]::GetAttributes($file)
        $forbidden = [IO.FileAttributes]::Directory -bor [IO.FileAttributes]::ReparsePoint
        if (($attributes -band $forbidden) -ne 0) { exit 1 }
        $current = [Convert]::ToBase64String([IO.File]::ReadAllBytes($file))
        if ($current -cne $update.before) { exit 1 }
        [IO.File]::Replace($temporary, $file, [NullString]::Value)
    }
} finally { [IO.File]::Delete($temporary) }
"#;
    let command = crate::native_command_launch::powershell(client, root, script, None)?;
    let command: Vec<_> = command.iter().map(String::as_str).collect();
    let input = STANDARD.encode(input.to_string());
    let result = client.process_with_input(root, &command, 10_000, 16_384, input.as_bytes())?;
    if result["exitCode"] != 0 {
        return Err(invalid(
            "The Windows source configuration changed or could not be saved.",
        ));
    }
    source_files::require_literal_metadata(&source_files::metadata(client, &file)?, "isFile")
}
