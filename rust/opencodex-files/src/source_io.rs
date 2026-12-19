use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};

use crate::{Failure, MAX_FRAME_BYTES, PROTOCOL_VERSION, SourceReply, SourceRequest, paths};

/// Handles one complete request from the process pipe, then releases all file handles.
pub fn serve(mut stdin: impl Read, mut output: impl Write) -> io::Result<()> {
    let mut input = Vec::new();
    (&mut stdin)
        .take((MAX_FRAME_BYTES + 1) as u64)
        .read_to_end(&mut input)?;
    let result = if input.len() > MAX_FRAME_BYTES {
        Err(Failure::new(
            "tooLarge",
            "The source file request is too large.",
        ))
    } else {
        execute(&input)
    };
    let mut reply = serde_json::to_vec(&SourceReply {
        version: PROTOCOL_VERSION,
        result,
    })?;
    if reply.len() >= MAX_FRAME_BYTES {
        reply = serde_json::to_vec(&SourceReply {
            version: PROTOCOL_VERSION,
            result: Err(Failure::new(
                "tooLarge",
                "The source file response is too large.",
            )),
        })?;
    }
    output.write_all(&reply)?;
    output.flush()
}

/// Checks the transport version and holds the shared source writer lock through publication.
fn execute(input: &[u8]) -> crate::FileResult<serde_json::Value> {
    let frame: SourceRequest = serde_json::from_slice(input)
        .map_err(|_| Failure::new("invalidPath", "Invalid source file request."))?;
    if frame.version != PROTOCOL_VERSION {
        return Err(Failure::new(
            "unsupported",
            "Incompatible source file protocol.",
        ));
    }
    if frame.request["type"] == "primaryDirectory" {
        let _writer = (frame.request["operation"] == "rename")
            .then(open_writer)
            .transpose()?;
        return crate::directories::execute(&frame.request);
    }
    if frame.request["type"] == "gitWorktree" {
        let _writer = open_writer()?;
        return crate::git_worktree::execute(&frame.request);
    }
    if matches!(
        frame.request["type"].as_str(),
        Some("workspaceDiskUsage" | "workspaceChanges")
    ) {
        return crate::workspace_measurements::execute(&frame.request);
    }
    let _writer = if frame.request["type"].as_str().is_some_and(crate::mutates) {
        Some(open_writer()?)
    } else {
        None
    };
    crate::execute(&frame.request, frame.grants, || Ok(()))
}

/// Serializes mutations from different desktop connections on their owning source.
fn open_writer() -> io::Result<File> {
    let helper = std::env::current_exe()?;
    let directory = helper
        .parent()
        .ok_or_else(|| io::Error::other("The file helper has no installation directory."))?;
    let path = directory.join("workspace-files.lock");
    if paths::metadata(&path)?
        .is_some_and(|metadata| !metadata.is_file() || paths::is_link(&metadata))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid source file writer lock.",
        ));
    }
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW).mode(0o600);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || paths::is_link(&metadata) {
        return Err(crate::invalid("Invalid source file writer lock."));
    }
    file.lock()?;
    Ok(file)
}
