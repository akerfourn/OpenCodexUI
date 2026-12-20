#[cfg(windows)]
use std::fs;
use std::io;
use std::path::Path;

pub(crate) use opencodex_files::directories::{Marker, inspect, missing};
pub(crate) use opencodex_files::paths::metadata;
#[cfg(windows)]
use opencodex_files::paths::rename_windows_once;

#[cfg(windows)]
use crate::application_wire::invalid;
#[cfg(windows)]
use crate::native_git_worktrees::literal_directory;

/// Renames within one volume while atomically refusing an existing destination.
#[cfg(windows)]
pub(crate) fn rename_entry_once(source: &Path, destination: &Path) -> io::Result<()> {
    let parent = source
        .parent()
        .ok_or_else(|| invalid("Expected a source directory parent."))?;
    literal_directory(parent)?;
    if crate::native_git_worktrees::is_link(&fs::symlink_metadata(source)?) {
        return Err(invalid("Expected a literal source entry."));
    }
    if !missing(destination)? {
        return Err(invalid("The move destination already exists."));
    }
    rename_windows_once(source, destination)
}

/// Keeps unsupported platforms from falling back to an overwriting rename.
#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub(crate) fn rename_entry_once(_: &Path, _: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "Exclusive workspace rename is unavailable on this platform.",
    ))
}

/// Renames within one filesystem while atomically refusing an existing destination.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn rename_entry_once(source: &Path, destination: &Path) -> io::Result<()> {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};
    let source = CString::new(source.as_os_str().as_bytes()).map_err(io::Error::other)?;
    let destination = CString::new(destination.as_os_str().as_bytes()).map_err(io::Error::other)?;
    // Both paths are validated C strings and these flags forbid replacement.
    #[cfg(target_os = "linux")]
    let result = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            source.as_ptr(),
            libc::AT_FDCWD,
            destination.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    #[cfg(target_os = "macos")]
    let result =
        unsafe { libc::renamex_np(source.as_ptr(), destination.as_ptr(), libc::RENAME_EXCL) };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
