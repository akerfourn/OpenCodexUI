mod access;
mod contents;
pub mod directories;
mod git_worktree;
#[cfg(target_os = "linux")]
mod linux_rename;
mod media;
mod mutations;
pub mod paths;
mod platform;
mod source_io;
mod visualizations;
pub mod workspace_measurements;

use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub use access::{Access, Grant, LinkAccess};
pub use source_io::serve;

/// Version of the private Rust source helper protocol.
pub const PROTOCOL_VERSION: u32 = 1;
/// Bounds JSON requests and replies, including base64 media and escaped editor text.
pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

/// Request enriched by the daemon with the grants for the exact saved worktree.
#[derive(Deserialize, Serialize)]
pub struct SourceRequest {
    pub version: u32,
    pub request: Value,
    pub grants: Vec<Grant>,
}

/// Result encoded by the executable running in the source filesystem.
#[derive(Deserialize, Serialize)]
pub struct SourceReply {
    pub version: u32,
    pub result: FileResult<Value>,
}

/// File operation result with an editor-compatible failure.
pub type FileResult<T> = Result<T, Failure>;

/// A filesystem error with the stable code understood by the explorer and editor.
#[derive(Debug, Deserialize, Serialize)]
pub struct Failure {
    pub code: String,
    pub details: String,
}

impl Failure {
    /// Preserves the error meaning independently of OS-specific display messages.
    pub fn new(code: &str, details: &str) -> Self {
        Self {
            code: code.into(),
            details: details.into(),
        }
    }
}

impl From<io::Error> for Failure {
    fn from(error: io::Error) -> Self {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if error.raw_os_error() == Some(libc::ELOOP) {
            return Self::new("symlink", "The symbolic link contains a cycle.");
        }
        #[cfg(windows)]
        if error.raw_os_error() == Some(1921) {
            return Self::new("symlink", "The symbolic link contains a cycle.");
        }
        let code = match error.kind() {
            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory => "notFound",
            io::ErrorKind::PermissionDenied => "accessDenied",
            io::ErrorKind::InvalidInput | io::ErrorKind::InvalidData => "invalidPath",
            io::ErrorKind::WouldBlock => "conflict",
            io::ErrorKind::AlreadyExists => "alreadyExists",
            io::ErrorKind::Unsupported => "unsupported",
            _ => "inaccessible",
        };
        Self {
            code: code.into(),
            details: error.to_string(),
        }
    }
}

/// Identifies operations whose effects occur in the selected filesystem.
pub fn supports(method: &str) -> bool {
    matches!(
        method,
        "workspaceFiles.list"
            | "workspaceFiles.stat"
            | "workspaceFiles.read"
            | "workspaceFiles.check"
            | "workspaceFiles.linkAccess"
            | "workspaceFiles.previewAsset"
            | "images.read"
            | "chatVisualizations.resolve"
    ) || mutates(method)
}

/// Identifies writes whose verification and publication must be serialized.
pub fn mutates(method: &str) -> bool {
    matches!(
        method,
        "workspaceFiles.save"
            | "workspaceFiles.copy"
            | "workspaceFiles.rename"
            | "workspaceFiles.delete"
    )
}

/// Executes one authorized request against the filesystem where this code runs.
pub fn execute(
    request: &Value,
    grants: Vec<Grant>,
    before_write: impl Fn() -> FileResult<()>,
) -> FileResult<Value> {
    let method = request["type"]
        .as_str()
        .filter(|method| supports(method))
        .ok_or_else(|| Failure::new("unsupported", "Unknown file operation."))?;
    if method == "images.read" {
        return image(request);
    }
    if method == "chatVisualizations.resolve" {
        return visualizations::resolve(request);
    }
    let target = &request["target"];
    let root = Path::new(required(target, "workspacePath")?);
    let relative = target["path"]
        .as_str()
        .ok_or_else(|| Failure::new("invalidPath", "Expected a workspace-relative path."))?;
    let tree = access::Tree::new(root, grants)?;
    let value = match method {
        "workspaceFiles.list" => tree.list(relative)?,
        "workspaceFiles.stat" => {
            let resolved = tree.resolve(relative, false)?;
            let kind = access::entry_kind(&resolved.metadata);
            let read_only =
                resolved.read_only || !platform::writable(&resolved.path, &resolved.metadata);
            json!({"kind":kind,"readOnly":read_only})
        }
        "workspaceFiles.read" => contents::read(&tree, relative, request)?,
        "workspaceFiles.check" => {
            let expected = required(request, "revision")?;
            json!(contents::read(&tree, relative, request)?["revision"] == expected)
        }
        "workspaceFiles.save" => contents::save(&tree, relative, request, before_write)?,
        "workspaceFiles.linkAccess" => json!(tree.link_access(relative)?),
        "workspaceFiles.previewAsset" => contents::asset(&tree, relative)?,
        _ => mutations::execute(&tree, relative, request, method, before_write)?,
    };
    tree.verify_root()?;
    Ok(value)
}

/// Allows explicit image artifacts outside the workspace while preserving source path semantics.
fn image(request: &Value) -> FileResult<Value> {
    let path = Path::new(required(request, "path")?);
    if path.is_absolute() {
        return contents::image(path);
    }
    let root = request["projectPath"]
        .as_str()
        .map(Path::new)
        .filter(|path| path.is_absolute())
        .ok_or_else(|| {
            Failure::new(
                "invalidPath",
                "Relative images require an absolute project path.",
            )
        })?;
    contents::image(&root.join(path))
}

/// Requires nonempty request fields without lossy conversion of source paths.
fn required<'a>(request: &'a Value, field: &str) -> FileResult<&'a str> {
    request[field]
        .as_str()
        .filter(|text| !text.trim().is_empty())
        .ok_or_else(|| Failure::new("invalidPath", &format!("Expected {field}.")))
}

/// Classifies invalid native paths with the same error kind as the desktop.
fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
