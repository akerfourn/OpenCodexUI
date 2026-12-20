use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::application_wire::invalid;
use crate::native_directory;
use crate::native_git_worktrees::{literal_directory, literal_file};
use crate::native_runtime::{Connected, required};
use crate::source_files;
use crate::source_paths::SourcePaths;

const FILE_PREFIX: &str = "[OpenCodexUI attached file]\n";
const FILE_DATA_PREFIX: &str = "data:application/octet-stream;base64,";
const MAX_FILE_BYTES: usize = 20 * 1024 * 1024;

/// Validated input before any implicit thread creation or staging on the selected source.
pub(crate) struct TurnInput(Vec<Part>);

enum Part {
    Item(Value),
    File { name: String, data: FileData },
}

enum FileData {
    Content(Vec<u8>),
    LocalPath { path: String, source: String },
}

impl TurnInput {
    /// Validates attachment encodings and the aggregate transfer size.
    pub fn parse(request: &Value) -> io::Result<Self> {
        let mut parts = Vec::new();
        if let Some(text) = request["text"]
            .as_str()
            .map(str::trim)
            .filter(|text| !text.is_empty())
        {
            parts.push(Part::Item(text_input(text)));
        }
        for item in request["references"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|item| item["type"] == "skill")
        {
            parts.push(Part::Item(
                json!({"type":"skill","name":required(item,"name")?,"path":required(item,"path")?}),
            ));
        }
        let mut remaining = MAX_FILE_BYTES;
        if !request["attachments"].is_null() {
            for item in request["attachments"]
                .as_array()
                .ok_or_else(|| invalid("Invalid attachment list."))?
            {
                let part = match item["kind"].as_str() {
                    Some("file") => Part::File {
                        name: required(item, "name")?.into(),
                        data: file_data(item, &mut remaining)?,
                    },
                    Some("image") => Part::Item(image(item)?),
                    _ => return Err(invalid("Unsupported attachment type.")),
                };
                parts.push(part);
            }
        }
        Ok(Self(parts))
    }

    /// Allows the existing no-op semantics for empty submissions.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Stages generic files under the owning engine's home using the shared history format.
    pub fn prepare(self, source: &Connected<'_>) -> io::Result<Vec<Value>> {
        self.0.into_iter().map(|part| match part {
            Part::Item(item) => Ok(item),
            Part::File { name, data } => {
                let path = match data {
                    FileData::LocalPath { path, source: owner } => {
                        if owner != source.source_id {
                            return Err(invalid("The attached file belongs to another Codex source; attach it again."));
                        }
                        verify_source_file(source, &path)?;
                        path
                    }
                    FileData::Content(bytes) => stage(source, &name, &bytes)?,
                };
                let marker = format!("{FILE_PREFIX}{}", json!({"name":name,"path":path,"sourceId":source.source_id}));
                Ok(text_input(&marker))
            }
        }).collect()
    }
}

/// Preserves the existing image wire conversion.
fn image(item: &Value) -> io::Result<Value> {
    let value = required(item, "value")?;
    match item["source"].as_str() {
        Some("dataUrl") => Ok(json!({"type":"image","url":value})),
        Some("localPath") => Ok(json!({"type":"imageFile","path":value})),
        _ => Err(invalid("Unsupported image attachment source.")),
    }
}

/// Preserves the text input shape used by Codex and by the legacy metadata marker.
fn text_input(text: &str) -> Value {
    json!({"type":"text","text":text,"textElements":[]})
}

/// Decodes only canonical, bounded uploads and preserves existing source-owned paths.
fn file_data(item: &Value, remaining: &mut usize) -> io::Result<FileData> {
    let value = required(item, "value")?;
    match item["source"].as_str() {
        Some("localPath") => Ok(FileData::LocalPath {
            path: value.into(),
            source: required(item, "sourceId")?.into(),
        }),
        Some("dataUrl") => {
            let encoded = value
                .strip_prefix(FILE_DATA_PREFIX)
                .filter(|encoded| encoded.len() <= remaining.div_ceil(3) * 4)
                .ok_or_else(invalid_upload)?;
            let bytes = STANDARD.decode(encoded).map_err(|_| invalid_upload())?;
            if bytes.len() > *remaining || STANDARD.encode(&bytes) != encoded {
                return Err(invalid_upload());
            }
            *remaining -= bytes.len();
            Ok(FileData::Content(bytes))
        }
        _ => Err(invalid("Unsupported file attachment source.")),
    }
}

/// Keeps invalid encodings and rejected uploads out of the model request.
fn invalid_upload() -> io::Error {
    invalid("Invalid file attachment or attachments exceed 20 MiB per message.")
}

/// Returns the normal renderer attachment DTO from a durable marker in a user item.
pub(crate) fn file_reference(text: &str, id: &str) -> Option<Value> {
    let marker: Value = serde_json::from_str(text.strip_prefix(FILE_PREFIX)?).ok()?;
    Some(
        json!({"id":id,"kind":"file","source":"localPath","name":marker["name"].as_str()?,
        "value":marker["path"].as_str()?,"sourceId":marker["sourceId"].as_str()?}),
    )
}

/// Checks a previously stored attachment in its original filesystem.
fn verify_source_file(source: &Connected<'_>, path: &str) -> io::Result<()> {
    match source.paths {
        SourcePaths::Host => verify_file(Path::new(path)),
        SourcePaths::Posix | SourcePaths::Custom => {
            source_files::require_literal_metadata(&source_files::metadata(source, path)?, "isFile")
        }
    }
}

/// Resolves only literal file paths within the local source's filesystem.
fn verify_file(path: &Path) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| invalid("Attachment has no parent directory."))?;
    literal_directory(parent)?;
    if !literal_file(path)? {
        return Err(invalid(
            "The attached file is no longer a regular file; attach it again.",
        ));
    }
    Ok(())
}

/// Keeps uploads on the source that will consume the stored attachment reference.
fn stage(source: &Connected<'_>, name: &str, bytes: &[u8]) -> io::Result<String> {
    match source.paths {
        SourcePaths::Host => stage_local(source.codex_home()?, name, bytes),
        SourcePaths::Posix | SourcePaths::Custom => stage_remote(source, name, bytes),
    }
}

/// Publishes remote bytes in a fresh source directory so transfers cannot overwrite prior attachments.
fn stage_remote(source: &Connected<'_>, name: &str, bytes: &[u8]) -> io::Result<String> {
    let mut directory = source.paths.normalize(source.codex_home()?)?;
    source_files::literal_directory(source, &directory)?;
    for component in ["opencodex-ui", "attachments"] {
        directory = source.paths.join(&directory, component);
        source_files::ensure_remote_directory(source, &directory)?;
    }
    let upload = source.paths.join(&directory, &Uuid::new_v4().to_string());
    source.call(
        "opencodex/fs/createDirectory",
        json!({"path":upload,"recursive":false}),
    )?;
    source_files::require_literal_metadata(
        &source_files::metadata(source, &upload)?,
        "isDirectory",
    )?;
    let path = source.paths.join(&upload, &safe_filename(name));
    source.call(
        "opencodex/fs/writeFile",
        json!({"path":path,"dataBase64":STANDARD.encode(bytes)}),
    )?;
    verify_source_file(source, &path)?;
    Ok(path)
}

/// Publishes complete content-addressed bytes, including concurrent imports of the same file.
fn stage_local(home: &str, name: &str, bytes: &[u8]) -> io::Result<String> {
    let home = Path::new(home);
    literal_directory(home)?;
    let digest = format!("{:x}", Sha256::digest(bytes));
    let directory = attachment_directory(home, &digest)?;
    let destination = directory.join(safe_filename(name));
    if native_directory::metadata(&destination)?.is_none() {
        let temp = directory.join(format!(".opencodex-{}.tmp", Uuid::new_v4()));
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temp)?;
        let result = (|| {
            file.write_all(bytes)?;
            file.sync_all()?;
            drop(file);
            native_directory::rename_entry_once(&temp, &destination)
        })();
        if let Err(error) = result {
            fs::remove_file(&temp)?;
            if native_directory::metadata(&destination)?.is_none() {
                return Err(error);
            }
        }
    }
    verify_file(&destination)?;
    let mut existing = Vec::with_capacity(bytes.len());
    File::open(&destination)?
        .take((bytes.len() + 1) as u64)
        .read_to_end(&mut existing)?;
    if existing != bytes {
        return Err(invalid(
            "The stored attachment differs from its selected content; attach it again.",
        ));
    }
    crate::native_git_worktrees::lexical_absolute(&destination)
}

/// Creates only OpenCodexUI's known directories and refuses symlink redirection.
fn attachment_directory(home: &Path, digest: &str) -> io::Result<PathBuf> {
    let mut path = home.to_path_buf();
    for component in ["opencodex-ui", "attachments", digest] {
        path.push(component);
        match fs::create_dir(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        literal_directory(&path)?;
    }
    Ok(path)
}

/// Uses the same bounded filename convention as the existing importer.
fn safe_filename(name: &str) -> String {
    let safe: String = name
        .encode_utf16()
        .map(|code| {
            let character = char::from_u32(u32::from(code)).unwrap_or('_');
            if character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-') {
                character
            } else {
                '_'
            }
        })
        .collect();
    let suffix = safe[safe.len().saturating_sub(120)..].trim_end_matches('.');
    let suffix = if suffix.is_empty() { "file" } else { suffix };
    format!("attachment-{suffix}")
}
