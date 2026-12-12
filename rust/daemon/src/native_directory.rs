use std::fs::{self, File, Metadata};
use std::io::{self, Read};
use std::path::Path;
use std::time::UNIX_EPOCH;

use sha2::{Digest, Sha256};

use crate::application_wire::invalid;
use crate::native_git_worktrees::{literal_directory, literal_file};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Marker {
    Missing,
    File,
    Directory,
}

pub(crate) struct Directory {
    pub identity: String,
    pub marker: Marker,
    pub marker_hash: Option<String>,
    pub looks_bare: bool,
}

/// Freezes literal directory identity and bounded Git marker evidence.
pub(crate) fn inspect(path: &Path) -> io::Result<Directory> {
    let identity = identity(path)?;
    let marker_path = path.join(".git");
    let (marker, marker_hash) = match metadata(&marker_path)? {
        Some(entry) if entry.is_dir() => {
            literal_directory(&marker_path)?;
            (Marker::Directory, None)
        }
        Some(entry) if entry.is_file() && literal_file(&marker_path)? => {
            let mut bytes = Vec::new();
            File::open(marker_path)?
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

/// Keeps the device, file ID and birth timestamp format readable by either backend.
pub(crate) fn identity(path: &Path) -> io::Result<String> {
    literal_directory(path)?;
    let metadata = fs::symlink_metadata(path)?;
    let (device, inode) = file_id(path, &metadata)?;
    if inode == 0 {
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
    Ok(format!("{device}:{inode}:{birth}"))
}

/// Reads the native device and inode for POSIX rename verification.
#[cfg(unix)]
pub(crate) fn file_id(_: &Path, metadata: &Metadata) -> io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    Ok((metadata.dev(), metadata.ino()))
}

/// Uses Windows' volume and file index even for directories opened as handles.
#[cfg(windows)]
pub(crate) fn file_id(path: &Path, _: &Metadata) -> io::Result<(u64, u64)> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };

    let file = open_attributes(path)?;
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
pub(crate) fn open_attributes(path: &Path) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
    };
    fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

/// Proves an absent leaf while requiring its parent to remain reachable.
pub(crate) fn missing(path: &Path) -> io::Result<bool> {
    literal_directory(
        path.parent()
            .ok_or_else(|| invalid("Expected a directory parent."))?,
    )?;
    Ok(metadata(path)?.is_none())
}

/// Distinguishes an absent entry from a broken link or denied inspection.
pub(crate) fn metadata(path: &Path) -> io::Result<Option<Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(entry) => Ok(Some(entry)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Moves a literal directory once, preserving the existing destination if one appears.
pub(crate) fn rename_once(source: &Path, destination: &Path) -> io::Result<()> {
    literal_directory(source)?;
    rename_entry_once(source, destination)
}

/// Renames within one volume while atomically refusing an existing destination.
#[cfg(windows)]
pub(crate) fn rename_entry_once(source: &Path, destination: &Path) -> io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::MoveFileExW;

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
    let source = windows_path(source)?;
    let destination = windows_path(destination)?;
    // Both strings are null-terminated and no replace or copy flag is enabled.
    if unsafe { MoveFileExW(source.as_ptr(), destination.as_ptr(), 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Keeps unsupported platforms from falling back to an overwriting rename.
#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub(crate) fn rename_entry_once(_: &Path, _: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "Exclusive workspace rename is unavailable on this platform.",
    ))
}

/// Prepares a literal Win32 path without resolving or following the final directory.
#[cfg(windows)]
fn windows_path(path: &Path) -> io::Result<Vec<u16>> {
    let path = crate::native_git_worktrees::lexical_absolute(path)?;
    if path.contains('\0') {
        return Err(invalid("Invalid Windows directory path."));
    }
    let verbatim = match path.strip_prefix(r"\\") {
        Some(unc) => format!(r"\\?\UNC\{unc}"),
        None => format!(r"\\?\{path}"),
    };
    Ok(verbatim.encode_utf16().chain([0]).collect())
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
