use std::fs::File;
use std::io::{self, Read};
use std::path::Path;
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::paths::{lexical_absolute, metadata, same_path};
use crate::{FileResult, invalid, platform, required};

/// Describes the literal Git marker without interpreting its contents as a path.
#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Marker {
    Missing,
    File,
    Directory,
}

/// Carries the directory evidence written in the shared primary move journal.
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Directory {
    pub identity: String,
    #[serde(rename = "markerKind")]
    pub marker: Marker,
    pub marker_hash: Option<String>,
    pub looks_bare: bool,
}

/// Processes backend-only directory operations in the source file helper.
pub(crate) fn execute(request: &Value) -> FileResult<Value> {
    let path = Path::new(required(request, "path")?);
    match required(request, "operation")? {
        "inspect" => Ok(json!(inspect(path)?)),
        "identity" => Ok(json!(identity(path)?)),
        "missing" => Ok(json!(missing(path)?)),
        "rename" => {
            let destination = Path::new(required(request, "destinationPath")?);
            rename(path, destination, required(request, "identity")?)?;
            Ok(Value::Null)
        }
        _ => Err(invalid("Unknown project directory operation.").into()),
    }
}

/// Freezes literal directory identity and bounded Git marker evidence.
pub fn inspect(path: &Path) -> io::Result<Directory> {
    let identity = identity(path)?;
    let marker_path = path.join(".git");
    let (marker, marker_hash) = match metadata(&marker_path)? {
        Some(entry) if entry.is_dir() => {
            platform::open_directory(&marker_path)?;
            (Marker::Directory, None)
        }
        Some(entry) if entry.is_file() => {
            let mut bytes = Vec::new();
            platform::open_file(&marker_path)?
                .take(65_537)
                .read_to_end(&mut bytes)?;
            if bytes.len() > 65_536 {
                return Err(invalid("Git marker is too large."));
            }
            (Marker::File, Some(format!("{:x}", Sha256::digest(bytes))))
        }
        Some(_) => return Err(invalid("Unsupported Git marker.")),
        None => (Marker::Missing, None),
    };
    let looks_bare = marker == Marker::Missing
        && metadata(&path.join("HEAD"))?.is_some_and(|entry| entry.is_file())
        && metadata(&path.join("objects"))?.is_some_and(|entry| entry.is_dir());
    Ok(Directory {
        identity,
        marker,
        marker_hash,
        looks_bare,
    })
}

/// Reads the same directory identity regardless of which backend opened the journal.
pub fn identity(path: &Path) -> io::Result<String> {
    let directory = platform::open_directory(path)?;
    directory_identity(&directory)
}

/// Matches the device, file ID and birth timestamp format used by the legacy worker.
fn directory_identity(directory: &File) -> io::Result<String> {
    let metadata = directory.metadata()?;
    let identity = platform::identity(directory, &metadata)?;
    if identity.file == 0 {
        return Err(invalid(
            "This filesystem does not expose a stable directory identity.",
        ));
    }
    let birth = match metadata.created() {
        Ok(time) => match time.duration_since(UNIX_EPOCH) {
            Ok(duration) => duration.as_nanos() as i128,
            Err(error) => -(error.duration().as_nanos() as i128),
        },
        Err(error) if error.kind() == io::ErrorKind::Unsupported => 0,
        Err(error) => return Err(error),
    };
    Ok(format!("{}:{}:{birth}", identity.device, identity.file))
}

/// Verifies an absent leaf while requiring its parent to remain reachable.
pub fn missing(path: &Path) -> io::Result<bool> {
    platform::open_directory(parent(path)?)?;
    Ok(metadata(path)?.is_none())
}

/// Moves the reviewed directory once without replacing another entry or copying across volumes.
pub fn rename(source: &Path, destination: &Path, expected: &str) -> io::Result<()> {
    let source = lexical_absolute(source)?;
    let destination = lexical_absolute(destination)?;
    if contains(&source, &destination) || contains(&destination, &source) {
        return Err(invalid("Move paths cannot contain each other."));
    }
    let source = Path::new(&source);
    let destination = Path::new(&destination);
    let from = platform::open_directory(parent(source)?)?;
    let to = platform::open_directory(parent(destination)?)?;
    let directory = platform::open_directory(source)?;
    if directory_identity(&directory)? != expected {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "Project directory identity changed before movement.",
        ));
    }
    if platform::identity(&directory, &directory.metadata()?)?.device
        != platform::identity(&to, &to.metadata()?)?.device
    {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Moving a project across filesystems requires a manual move.",
        ));
    }
    platform::move_entry(&from, source, &to, destination)
}

/// Checks literal ancestry with the source platform's path comparison rules.
fn contains(root: &str, path: &str) -> bool {
    Path::new(path)
        .ancestors()
        .filter_map(Path::to_str)
        .any(|ancestor| same_path(ancestor, root))
}

/// Requires a named directory entry under a literal parent.
fn parent(path: &Path) -> io::Result<&Path> {
    path.parent()
        .ok_or_else(|| invalid("Expected a directory parent."))
}
