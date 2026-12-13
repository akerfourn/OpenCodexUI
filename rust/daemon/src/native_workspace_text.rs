use std::fs::{File, canonicalize};
use std::io::{self, Read};
use std::path::Path;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::application_wire::invalid;
use crate::native_git_worktrees::is_link;
use crate::native_runtime::{Context, required};
use crate::native_tool_context::checkout;
use crate::native_worktree_activity::source_guard;

const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;

struct ReadFailure {
    code: &'static str,
    details: String,
}

impl ReadFailure {
    /// Preserves the file error code independently of its display message.
    fn new(code: &'static str, details: &str) -> Self {
        Self {
            code,
            details: details.into(),
        }
    }
}

impl From<io::Error> for ReadFailure {
    fn from(error: io::Error) -> Self {
        let code = match error.kind() {
            io::ErrorKind::NotFound => "notFound",
            io::ErrorKind::PermissionDenied => "accessDenied",
            io::ErrorKind::InvalidInput | io::ErrorKind::InvalidData => "invalidPath",
            io::ErrorKind::WouldBlock => "conflict",
            io::ErrorKind::Unsupported => "unsupported",
            _ => "inaccessible",
        };
        Self {
            code,
            details: error.to_string(),
        }
    }
}

/// Supplies a read-only working file and change checks for the native Git diff viewer.
pub(crate) fn execute(context: &Context, request: &Value, method: &str) -> io::Result<Value> {
    let target = &request["target"];
    let snapshot = match read(context, target) {
        Ok(snapshot) => snapshot,
        Err(error) => return Ok(json!({"ok":false,"code":error.code,"details":error.details})),
    };
    if method == "workspaceFiles.check" {
        let revision = required(request, "revision")?;
        return Ok(json!({"ok":true,"value":snapshot["revision"] == revision}));
    }
    Ok(json!({"ok":true,"value":snapshot}))
}

/// Opens a literal file below its persisted local workspace, without consulting other sources.
fn read(context: &Context, target: &Value) -> Result<Value, ReadFailure> {
    let scope = json!({"workspaceId":required(target,"workspaceId")?,
        "projectId":required(target,"projectId")?,"sourceId":required(target,"sourceId")?,
        "projectPath":required(target,"workspacePath")?});
    let (root, source) = checkout(context, &scope)?;
    if source.kind != "local" {
        return Err(ReadFailure::new(
            "unsupported",
            "Reading files from this source requires the desktop compatibility backend.",
        ));
    }
    let relative = required(target, "path")?;
    if relative.contains(['\0', '\\'])
        || (cfg!(windows) && relative.contains(':'))
        || relative
            .split('/')
            .any(|part| matches!(part, "" | "." | ".."))
    {
        return Err(ReadFailure::new(
            "invalidPath",
            "File path must be relative to the workspace.",
        ));
    }
    let _guard = source_guard(context, &source.id, false)?;
    let workspace = canonicalize(&root)?;
    let path = workspace.join(relative);
    let file = literal_file(&path)?;
    let snapshot = snapshot(file)?;
    let (current, _) = checkout(context, &scope)?;
    if current != root || canonicalize(&current)? != workspace {
        return Err(ReadFailure::new(
            "unavailable",
            "The workspace changed while reading the file.",
        ));
    }
    Ok(snapshot)
}

/// Reads bounded bytes from one handle and uses their hash as the document revision.
fn snapshot(mut file: File) -> Result<Value, ReadFailure> {
    let before = file.metadata()?;
    if !before.is_file() || is_link(&before) {
        return Err(ReadFailure::new(
            "binary",
            "Only literal regular files can be opened.",
        ));
    }
    if before.len() > MAX_FILE_BYTES {
        return Err(too_large());
    }
    let mut bytes = Vec::new();
    (&mut file)
        .take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(too_large());
    }
    let after = file.metadata()?;
    if before.len() != after.len() || before.modified()? != after.modified()? {
        return Err(ReadFailure::new(
            "conflict",
            "File changed while being read; retry.",
        ));
    }
    if bytes
        .iter()
        .any(|byte| matches!(byte, 0..=8 | 11 | 14..=31))
    {
        return Err(ReadFailure::new(
            "binary",
            "Binary content is not supported as text.",
        ));
    }
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| ReadFailure::new("encoding", "Only valid UTF-8 text can be opened."))?;
    let content = text.strip_prefix('\u{feff}').unwrap_or(text);
    let revision = format!("{:x}", Sha256::digest(&bytes));
    Ok(
        json!({"content":content,"revision":revision,"bom":content.len()!=text.len(),
        "eol":line_endings(content),"readOnly":true}),
    )
}

/// Distinguishes conventional and mixed line endings for the existing viewer format.
fn line_endings(content: &str) -> &'static str {
    let crlf = content.contains("\r\n");
    let rest = content.replace("\r\n", "");
    if rest.contains('\r') || (crlf && rest.contains('\n')) {
        "mixed"
    } else if crlf {
        "crlf"
    } else {
        "lf"
    }
}

/// Refuses symlink traversal at every component and bounds file opening to an anchored parent.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn literal_file(path: &Path) -> io::Result<File> {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;
    use std::path::Component;

    let mut parts = path.components().peekable();
    if parts.next() != Some(Component::RootDir) {
        return Err(invalid("Expected an absolute workspace file path."));
    }
    let mut directory = File::open("/")?;
    while let Some(part) = parts.next() {
        let Component::Normal(name) = part else {
            return Err(invalid("Expected a literal workspace file path."));
        };
        let name =
            CString::new(name.as_bytes()).map_err(|_| invalid("Invalid workspace file name."))?;
        let leaf = parts.peek().is_none();
        let kind = if leaf {
            libc::O_NONBLOCK
        } else {
            libc::O_DIRECTORY
        };
        let flags = libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | kind;
        // The input name and current directory descriptor remain valid during this call.
        let descriptor = unsafe { libc::openat(directory.as_raw_fd(), name.as_ptr(), flags) };
        if descriptor < 0 {
            return Err(io::Error::last_os_error());
        }
        // openat returned a new descriptor owned by this scope.
        directory = unsafe { File::from_raw_fd(descriptor) };
    }
    Ok(directory)
}

/// Verifies the opened Windows handle still names the requested literal path.
#[cfg(windows)]
fn literal_file(path: &Path) -> io::Result<File> {
    use std::fs::OpenOptions;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_OPEN_REPARSE_POINT, GetFinalPathNameByHandleW,
    };

    use crate::native_git_worktrees::{lexical_absolute, literal_directory, same_path};

    let parent = path
        .parent()
        .ok_or_else(|| invalid("Expected a workspace file parent."))?;
    literal_directory(parent)?;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let mut resolved = vec![0u16; 32_768];
    // The buffer has the given capacity and the file handle is kept open throughout the call.
    let length = unsafe {
        GetFinalPathNameByHandleW(
            file.as_raw_handle(),
            resolved.as_mut_ptr(),
            resolved.len() as u32,
            0,
        )
    } as usize;
    if length == 0 {
        return Err(io::Error::last_os_error());
    }
    let resolved = resolved
        .get(..length)
        .ok_or_else(|| invalid("Workspace file path is too long."))?;
    let resolved =
        String::from_utf16(resolved).map_err(|_| invalid("Invalid workspace file path."))?;
    if !same_path(
        &lexical_absolute(Path::new(&resolved))?,
        &lexical_absolute(path)?,
    ) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "The workspace file resolves outside its literal path.",
        ));
    }
    Ok(file)
}

/// Reports an unavailable native read on platforms without a supported file-handle check.
#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn literal_file(_: &Path) -> io::Result<File> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "Native file reads are unavailable on this platform.",
    ))
}

/// Matches the renderer's bounded text size limit.
fn too_large() -> ReadFailure {
    ReadFailure::new("tooLarge", "Maximum supported text size: 2 MiB.")
}
