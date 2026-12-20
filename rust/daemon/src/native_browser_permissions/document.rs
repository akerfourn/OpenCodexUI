use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{self, Read, Write};
use std::path::Path;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use toml_edit::{Array, DocumentMut, Item, Table, value};

use crate::application_wire::invalid;
use crate::json_file::JsonFile;
use crate::native_directory::metadata;
use crate::native_git_worktrees::{is_link, lexical_absolute, literal_directory};
use crate::native_profile::string;

const MAX_BYTES: u64 = 1024 * 1024;
const RESOURCES: &[&str] = &["origins", "downloads", "uploads", "full_cdp"];
const DECISIONS: &[&str] = &["allowed", "denied"];

pub(super) struct Document {
    pub summary: Value,
    pub content: Option<String>,
    permissions: Option<Permissions>,
}

/// Reads a bounded literal TOML file and computes the same opaque revision as the legacy backend.
pub(super) fn read(path: &Path) -> io::Result<Document> {
    check_parents(path)?;
    let (content, permissions) = match metadata(path)? {
        Some(entry) if entry.is_file() && !is_link(&entry) && entry.len() <= MAX_BYTES => {
            let file = open_literal(path)?;
            let entry = file.metadata()?;
            if !entry.is_file() || is_link(&entry) {
                return Err(invalid(
                    "BROWSER_FORMAT: Expected a regular permissions file.",
                ));
            }
            let mut content = String::new();
            file.take(MAX_BYTES + 1)
                .read_to_string(&mut content)
                .map_err(|error| {
                    invalid(&format!(
                        "BROWSER_FORMAT: Could not read permissions: {}.",
                        error.kind()
                    ))
                })?;
            if content.len() as u64 > MAX_BYTES {
                return Err(invalid("BROWSER_FORMAT: Permissions file is too large."));
            }
            (Some(content), Some(entry.permissions()))
        }
        Some(_) => {
            return Err(invalid(
                "BROWSER_FORMAT: Expected a bounded regular permissions file.",
            ));
        }
        None => (None, None),
    };
    let parsed = parse(content.as_deref().unwrap_or(""))?;
    let entries = rules(&parsed)?;
    let mut revision = Sha256::new();
    match &content {
        Some(content) => {
            revision.update(b"file:");
            revision.update(content.as_bytes());
        }
        None => revision.update(b"missing"),
    }
    let revision = format!("{:x}", revision.finalize());
    Ok(Document {
        summary: json!({"path":lexical_absolute(path)?,"entries":entries,"revision":revision}),
        content,
        permissions,
    })
}

/// Checks the nearest existing parent and all of its ancestors before reading or publishing a file.
pub(super) fn check_parents(path: &Path) -> io::Result<()> {
    for ancestor in path.ancestors().skip(1) {
        if metadata(ancestor)?.is_some() {
            literal_directory(ancestor).map_err(|_| {
                invalid("BROWSER_FORMAT: Expected a literal permissions directory.")
            })?;
            break;
        }
    }
    Ok(())
}

/// Avoids following a substituted symbolic leaf between the metadata check and the file open.
fn open_literal(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    options.open(path)
}

/// Atomically replaces only the reviewed revision and retains its previous bytes as a backup.
pub(super) fn write(path: &Path, original: &Document, text: &str) -> io::Result<()> {
    if text.len() as u64 > MAX_BYTES {
        return Err(invalid("BROWSER_FORMAT: Permissions file is too large."));
    }
    check_parents(path)?;
    let directory = path.parent().expect("browser permissions has a parent");
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .expect("validated permissions name");
    JsonFile::new(directory, name).replace(
        |file| write_private(file, text, original.permissions.as_ref()),
        |temporary| {
            ensure_revision(path, original)?;
            if let Some(previous) = &original.content {
                let backup = format!("{name}.opencodexui.bak");
                JsonFile::new(directory, &backup).replace(
                    |file| write_private(file, previous, None),
                    |temporary| {
                        check_parents(path)?;
                        fs::rename(temporary, directory.join(&backup))
                    },
                )?;
                ensure_revision(path, original)?;
                fs::rename(temporary, path)
            } else {
                crate::native_directory::rename_entry_once(temporary, path)
            }
        },
    )
}

/// Checks both path safety and contents again just before publication.
fn ensure_revision(path: &Path, original: &Document) -> io::Result<()> {
    if read(path)?.summary["revision"] != original.summary["revision"] {
        return Err(invalid(
            "BROWSER_CONFLICT: Permissions changed. Refresh before saving.",
        ));
    }
    Ok(())
}

/// Writes replacement content using an existing Unix mode or a private mode for new files and backups.
fn write_private(file: &mut File, text: &str, _existing: Option<&Permissions>) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = _existing
            .map(|permissions| permissions.mode() & 0o777)
            .unwrap_or(0o600);
        file.set_permissions(Permissions::from_mode(mode))?;
    }
    file.write_all(text.as_bytes())
}

/// Applies the single explicit rule while preserving unknown TOML and unrelated settings.
pub(super) fn change(content: &str, change: &Value) -> io::Result<String> {
    let message = || invalid("BROWSER_INVALID: Invalid browser permission.");
    let resource = string(&change["resource"])
        .filter(|value| RESOURCES.contains(value))
        .ok_or_else(message)?;
    let decision = string(&change["decision"])
        .filter(|value| DECISIONS.contains(value) || *value == "reset")
        .ok_or_else(message)?;
    let pattern = string(&change["pattern"])
        .filter(|pattern| {
            !pattern.trim().is_empty()
                && pattern.encode_utf16().take(2049).count() <= 2048
                && !pattern.contains(['\0', '\r', '\n'])
        })
        .ok_or_else(message)?;
    let mut document = parse(content)?;
    rules(&document)?;
    if document.get(resource).is_none() {
        if decision == "reset" {
            return Ok(content.to_owned());
        }
        document[resource] = Item::Table(Table::new());
    }
    let table = document
        .get_mut(resource)
        .and_then(Item::as_table_like_mut)
        .expect("validated permission table");
    for label in DECISIONS {
        if let Some(array) = table.get_mut(label).and_then(Item::as_array_mut) {
            for index in (0..array.len()).rev() {
                if array.get(index).and_then(toml_edit::Value::as_str) == Some(pattern) {
                    array.remove(index);
                }
            }
            if decision == *label {
                array.push(pattern);
            }
        } else if decision == *label {
            let mut array = Array::new();
            array.push(pattern);
            table.insert(label, value(array));
        }
    }
    Ok(document.to_string())
}

/// Parses the plugin file without exposing raw invalid file contents in errors.
fn parse(content: &str) -> io::Result<DocumentMut> {
    content
        .parse()
        .map_err(|_| invalid("BROWSER_FORMAT: Invalid browser permissions TOML."))
}

/// Validates the known section shapes and preserves exact rule spelling and display order.
fn rules(document: &DocumentMut) -> io::Result<Vec<Value>> {
    let mut entries = Vec::new();
    for resource in RESOURCES {
        let Some(section) = document.get(resource) else {
            continue;
        };
        let table = section
            .as_table_like()
            .ok_or_else(|| invalid(&format!("BROWSER_FORMAT: {resource} must be a table.")))?;
        for decision in DECISIONS {
            let Some(patterns) = table.get(decision) else {
                continue;
            };
            let expected = || {
                invalid(&format!(
                    "BROWSER_FORMAT: {resource}.{decision} must be an array of strings."
                ))
            };
            let array = patterns.as_array().ok_or_else(expected)?;
            let mut seen = BTreeSet::new();
            for pattern in array.iter() {
                let pattern = pattern.as_str().ok_or_else(expected)?;
                if seen.insert(pattern) {
                    entries
                        .push(json!({"resource":resource,"decision":decision,"pattern":pattern}));
                }
            }
        }
    }
    Ok(entries)
}
