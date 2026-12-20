#[cfg(windows)]
use std::fs::File;
use std::fs::{self, Metadata};
use std::io;
use std::path::{Component, Path, PathBuf};

use crate::invalid;

/// Accepts only actual directory hierarchies, refusing junctions and symbolic links.
pub fn literal_directory(path: &Path) -> io::Result<()> {
    lexical_absolute(path)?;
    for directory in path.ancestors() {
        let metadata = fs::symlink_metadata(directory)?;
        if !metadata.is_dir() || is_link(&metadata) {
            return Err(invalid(
                "Expected a literal directory without symbolic links.",
            ));
        }
    }
    Ok(())
}

/// Detects Windows reparse points as well as symlinks on other platforms.
pub fn is_link(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}

/// Checks that an existing managed file is not a symbolic link or reparse point.
pub fn literal_file(path: &Path) -> io::Result<bool> {
    let metadata = fs::symlink_metadata(path)?;
    Ok(metadata.is_file() && !is_link(&metadata))
}

/// Canonicalizes a directory and strips the Windows namespace used by the OS API.
pub fn native_path(path: &Path) -> io::Result<String> {
    lexical_absolute(&path.canonicalize()?)
}

/// Preserves a native absolute path while rejecting unresolved traversal.
pub fn lexical_absolute(path: &Path) -> io::Result<String> {
    if !path.is_absolute()
        || path
            .components()
            .any(|part| matches!(part, Component::ParentDir))
    {
        return Err(invalid("Expected a literal absolute path."));
    }
    let normalized = path.components().collect::<PathBuf>();
    let text = normalized
        .to_str()
        .ok_or_else(|| invalid("Unsupported non-UTF-8 path."))?;
    #[cfg(windows)]
    {
        if let Some(unc) = text.strip_prefix(r"\\?\UNC\") {
            return Ok(format!(r"\\{unc}"));
        }
        Ok(text
            .strip_prefix(r"\\?\")
            .unwrap_or(text)
            .replace('/', "\\"))
    }
    #[cfg(not(windows))]
    Ok(text.to_owned())
}

/// Compares paths using the current source's native path conventions.
pub fn same_path(left: &str, right: &str) -> bool {
    if cfg!(windows) {
        left.replace('/', "\\")
            .eq_ignore_ascii_case(&right.replace('/', "\\"))
    } else {
        left == right
    }
}

/// Reads the native device and inode for POSIX rename verification.
#[cfg(unix)]
pub fn file_id(_: &Path, metadata: &Metadata) -> io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    Ok((metadata.dev(), metadata.ino()))
}

/// Uses Windows' volume and file index even for directories opened as handles.
#[cfg(windows)]
pub fn file_id(path: &Path, _: &Metadata) -> io::Result<(u64, u64)> {
    handle_id(&open_attributes(path)?)
}

/// Identifies the actual opened file or directory independently of its pathname.
#[cfg(windows)]
pub fn handle_id(file: &File) -> io::Result<(u64, u64)> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };

    let mut information = BY_HANDLE_FILE_INFORMATION::default();
    // The open handle outlives the call and the output points to writable storage.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut information) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let index =
        (u64::from(information.nFileIndexHigh) << 32) | u64::from(information.nFileIndexLow);
    Ok((u64::from(information.dwVolumeSerialNumber), index))
}

/// Opens a Windows entry for metadata access without following a reparse point.
#[cfg(windows)]
pub fn open_attributes(path: &Path) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
    };
    fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

/// Distinguishes an absent entry from a broken link or denied inspection.
pub fn metadata(path: &Path) -> io::Result<Option<Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(entry) => Ok(Some(entry)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Moves a literal leaf between verified parent directories without replacing a destination.
#[cfg(windows)]
pub fn rename_windows_once(source: &Path, destination: &Path) -> io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::MoveFileExW;

    let source = windows_path(source)?;
    let destination = windows_path(destination)?;
    // Both strings are null-terminated and no replace or copy flag is enabled.
    if unsafe { MoveFileExW(source.as_ptr(), destination.as_ptr(), 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Prepares a literal Win32 path without resolving or following the final directory.
#[cfg(windows)]
fn windows_path(path: &Path) -> io::Result<Vec<u16>> {
    let path = lexical_absolute(path)?;
    if path.contains('\0') {
        return Err(invalid("Invalid Windows directory path."));
    }
    let verbatim = match path.strip_prefix(r"\\") {
        Some(unc) => format!(r"\\?\UNC\{unc}"),
        None => format!(r"\\?\{path}"),
    };
    Ok(verbatim.encode_utf16().chain([0]).collect())
}
