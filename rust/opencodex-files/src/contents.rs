use std::fs::{File, Metadata};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::access::{Resolved, Tree, equal};
use super::{Failure, FileResult, media, platform};

const MAX_TEXT: u64 = 2 * 1024 * 1024;
const MAX_MEDIA: u64 = 10 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Endings {
    Lf,
    Crlf,
    Mixed,
}

struct Snapshot {
    value: Value,
    metadata: Metadata,
    endings: Endings,
}

/// Reads a text or media document after resolving its grants and filename.
pub(super) fn read(tree: &Tree, relative: &str, request: &Value) -> FileResult<Value> {
    let target = tree.resolve(relative, false)?;
    Ok(read_snapshot(&tree.root, &target, request)?.value)
}

/// Reads an allowlisted preview asset using the same scoped file access as the editor.
pub(super) fn asset(tree: &Tree, relative: &str) -> FileResult<Value> {
    let target = tree.resolve(relative, false)?;
    let mime = media::asset_mime(&target.path)?;
    let (mut file, before) = open(&target.path)?;
    let bytes = read_remaining(&mut file, &before, Vec::new(), MAX_MEDIA)?;
    Ok(json!({"dataBase64":STANDARD.encode(&bytes),"byteLength":bytes.len(),"mimeType":mime}))
}

/// Reads bounded UTF-8 for an isolated HTML preview.
pub(super) fn visualization_text(path: &Path) -> FileResult<String> {
    let (mut file, before) = open(path)?;
    let bytes = read_remaining(&mut file, &before, Vec::new(), 1024 * 1024)?;
    reject_binary(&bytes)?;
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| Failure::new("encoding", "Only valid UTF-8 text can be opened."))?;
    Ok(text.strip_prefix('\u{feff}').unwrap_or(text).to_owned())
}

/// Reads recognized image content for Codex-generated artifacts in an explicit local source.
pub(super) fn image(path: &Path) -> FileResult<Value> {
    let path = path.canonicalize()?;
    let parent = path
        .parent()
        .ok_or_else(|| Failure::new("invalidPath", "Expected an image parent directory."))?;
    let (mut file, before) = open(&path)?;
    let header = header(&mut file)?;
    let Some(media @ media::Media::Image(_)) =
        media::detect(&header, &path, &json!({"previewImages":true}))?
    else {
        return Err(Failure::new(
            "unsupported",
            "Only image files can be previewed.",
        ));
    };
    let bytes = read_remaining(&mut file, &before, header, MAX_MEDIA)?;
    let revision = revision(parent, &path, &file, &before, &bytes)?;
    Ok(media.snapshot(&bytes, &revision))
}

/// Saves the reviewed revision by replacing it after content and access revalidation.
pub(super) fn save(
    tree: &Tree,
    relative: &str,
    request: &Value,
    verify_workspace: impl FnOnce() -> FileResult<()>,
) -> FileResult<Value> {
    let target = tree.resolve(relative, false).map_err(save_error)?;
    if target.read_only {
        return Err(Failure::new("readOnly", "External access is read-only."));
    }
    let current = read_snapshot(&tree.root, &target, &Value::Null).map_err(save_error)?;
    if request["revision"] != current.value["revision"] {
        return Err(Failure::new(
            "conflict",
            "The file changed on disk. Reload before saving.",
        ));
    }
    if current.value["readOnly"] == true {
        return Err(Failure::new(
            "readOnly",
            "File is read-only or has mixed line endings.",
        ));
    }
    let bytes = save_bytes(request, &current)?;
    let parent = target
        .path
        .parent()
        .ok_or_else(|| Failure::new("invalidPath", "Expected a file parent directory."))?;
    let staged = Replacement::create(parent, &bytes, &current.metadata)?;
    let latest = tree.resolve(relative, false).map_err(save_error)?;
    if latest.read_only
        || !equal(&target.path, &latest.path)
        || read_snapshot(&tree.root, &latest, &Value::Null)?.value["revision"]
            != current.value["revision"]
    {
        return Err(Failure::new(
            "conflict",
            "The file changed before the save could complete.",
        ));
    }
    verify_workspace()?;
    tree.verify_root()?;
    staged.publish(&latest.path)?;
    Ok(read_snapshot(&tree.root, &latest, &Value::Null)?.value)
}

/// Preserves the existing save failure for files removed after opening.
fn save_error(mut failure: Failure) -> Failure {
    if failure.code == "notFound" {
        failure.code = "inaccessible".into();
    }
    failure
}

/// Converts the editor buffer to the original BOM and newline format.
fn save_bytes(request: &Value, snapshot: &Snapshot) -> FileResult<Vec<u8>> {
    let bom = snapshot.value["bom"] == true;
    let content = request["content"]
        .as_str()
        .filter(|_| request["bom"].as_bool() == Some(bom))
        .ok_or_else(|| Failure::new("encoding", "The original file encoding must be preserved."))?;
    if content.len() as u64 > MAX_TEXT {
        return Err(too_large(MAX_TEXT));
    }
    reject_binary(content.as_bytes())?;
    let normalized = content.replace("\r\n", "\n").replace('\r', "\n");
    let normalized = match snapshot.endings {
        Endings::Crlf => normalized.replace('\n', "\r\n"),
        _ => normalized,
    };
    let mut bytes = Vec::new();
    if bom {
        bytes.extend_from_slice(b"\xef\xbb\xbf");
    }
    bytes.extend_from_slice(normalized.as_bytes());
    if bytes.len() as u64 > MAX_TEXT {
        return Err(too_large(MAX_TEXT));
    }
    Ok(bytes)
}

/// Reads from one literal file handle and preserves format and write permissions.
fn read_snapshot(root: &Path, target: &Resolved, request: &Value) -> FileResult<Snapshot> {
    let (mut file, metadata) = open(&target.path)?;
    let header = header(&mut file)?;
    let media = media::detect(&header, &target.path, request)?;
    let max = if media.is_some() { MAX_MEDIA } else { MAX_TEXT };
    let bytes = read_remaining(&mut file, &metadata, header, max)?;
    let revision = revision(root, &target.path, &file, &metadata, &bytes)?;
    if let Some(media) = media {
        return Ok(Snapshot {
            value: media.snapshot(&bytes, &revision),
            metadata,
            endings: Endings::Lf,
        });
    }
    reject_binary(&bytes)?;
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| Failure::new("encoding", "Only valid UTF-8 text can be opened."))?;
    let content = text.strip_prefix('\u{feff}').unwrap_or(text);
    let endings = line_endings(content);
    let eol = match endings {
        Endings::Lf => "lf",
        Endings::Crlf => "crlf",
        Endings::Mixed => "mixed",
    };
    let read_only = target.read_only
        || endings == Endings::Mixed
        || !platform::writable(&target.path, &metadata);
    let value = json!({"content":content,"revision":revision,"bom":content.len()!=text.len(),
        "eol":eol,"readOnly":read_only});
    Ok(Snapshot {
        value,
        metadata,
        endings,
    })
}

/// Keeps special files out of the byte reader, including entries changed after resolution.
fn open(path: &Path) -> FileResult<(File, Metadata)> {
    if !std::fs::symlink_metadata(path)?.is_file() {
        return Err(Failure::new("binary", "Only regular files can be opened."));
    }
    let file = platform::open_file(path)?;
    let metadata = file.metadata()?;
    Ok((file, metadata))
}

/// Bounds the initial read used for media recognition.
fn header(file: &mut File) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    file.take(4096).read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// Checks size both before and after the read and rejects a changing file.
fn read_remaining(
    file: &mut File,
    before: &Metadata,
    mut bytes: Vec<u8>,
    limit: u64,
) -> FileResult<Vec<u8>> {
    if before.len() > limit {
        return Err(too_large(limit));
    }
    file.take(limit + 1 - bytes.len() as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(too_large(limit));
    }
    let after = file.metadata()?;
    if before.len() != after.len() || before.modified()? != after.modified()? {
        return Err(Failure::new(
            "conflict",
            "File changed while being read; retry.",
        ));
    }
    Ok(bytes)
}

/// Includes the target identity and metadata so identically sized replacement files conflict.
fn revision(
    root: &Path,
    path: &Path,
    file: &File,
    metadata: &Metadata,
    bytes: &[u8],
) -> FileResult<String> {
    let identity = platform::identity(file, metadata)?;
    let timestamp = match metadata.modified()?.duration_since(UNIX_EPOCH) {
        Ok(duration) => duration.as_nanos() as i128,
        Err(error) => -(error.duration().as_nanos() as i128),
    };
    let mut digest = Sha256::new();
    digest.update(
        json!([
            root,
            path,
            identity.device,
            identity.file,
            timestamp.to_string()
        ])
        .to_string(),
    );
    digest.update(bytes);
    Ok(format!("{:x}", digest.finalize()))
}

/// Distinguishes conventional and mixed line endings for lossless saves.
fn line_endings(content: &str) -> Endings {
    let crlf = content.contains("\r\n");
    let rest = content.replace("\r\n", "");
    if rest.contains('\r') || (crlf && rest.contains('\n')) {
        Endings::Mixed
    } else if crlf {
        Endings::Crlf
    } else {
        Endings::Lf
    }
}

/// Rejects the binary control bytes unsupported by the text editor.
fn reject_binary(bytes: &[u8]) -> FileResult<()> {
    if bytes
        .iter()
        .any(|byte| matches!(byte, 0..=8 | 11 | 14..=31))
    {
        return Err(Failure::new(
            "binary",
            "Binary content is not supported as text.",
        ));
    }
    Ok(())
}

/// Preserves the text and media size limits already used by the desktop.
fn too_large(limit: u64) -> Failure {
    Failure::new(
        "tooLarge",
        if limit == MAX_TEXT {
            "Maximum supported text size: 2 MiB."
        } else {
            "Maximum supported media size: 10 MiB."
        },
    )
}

struct Replacement {
    parent: File,
    temporary: PathBuf,
    pending: bool,
}

impl Replacement {
    /// Stages complete bytes beside the target and synchronizes them before replacing anything.
    fn create(parent: &Path, bytes: &[u8], metadata: &Metadata) -> FileResult<Self> {
        let temporary = parent.join(format!(".opencodex-save-{}", Uuid::new_v4()));
        let parent = platform::open_directory(parent)?;
        let mut file = platform::create_temporary(&parent, &temporary)?;
        let replacement = Self {
            parent,
            temporary,
            pending: true,
        };
        let write = file
            .write_all(bytes)
            .and_then(|()| platform::preserve_permissions(&file, metadata))
            .and_then(|()| file.sync_all());
        drop(file);
        write?;
        Ok(replacement)
    }

    /// Publishes only into the directory that originally received the temporary file.
    fn publish(mut self, destination: &Path) -> FileResult<()> {
        let directory = destination
            .parent()
            .ok_or_else(|| Failure::new("invalidPath", "Expected a file parent directory."))?;
        let current = platform::open_directory(directory)?;
        if platform::identity(&current, &current.metadata()?)?
            != platform::identity(&self.parent, &self.parent.metadata()?)?
        {
            return Err(Failure::new(
                "conflict",
                "The destination directory changed during the save.",
            ));
        }
        platform::replace(&self.parent, &self.temporary, destination)?;
        self.pending = false;
        Ok(())
    }
}

impl Drop for Replacement {
    /// Removes an unpublished temporary without touching the original file.
    fn drop(&mut self) {
        if self.pending
            && let Err(error) = platform::remove_temporary(&self.parent, &self.temporary)
            && error.kind() != io::ErrorKind::NotFound
        {
            eprintln!("Unable to remove a workspace save temporary: {error}");
        }
    }
}
