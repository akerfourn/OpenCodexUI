use std::fs::{File, Metadata};
use std::io;
use std::path::Path;

use crate::invalid;
use crate::paths::{self, is_link};

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Identity {
    pub device: u64,
    pub file: u64,
}

/// Binds verification to the opened entry, even after its name is reused.
pub(super) fn identity(handle: &File, metadata: &Metadata) -> io::Result<Identity> {
    let _ = (handle, metadata);
    #[cfg(unix)]
    let (device, file) = paths::file_id(Path::new(""), metadata)?;
    #[cfg(windows)]
    let (device, file) = paths::handle_id(handle)?;
    Ok(Identity { device, file })
}

/// Opens a verified literal regular file for bounded reads.
pub(super) fn open_file(path: &Path) -> io::Result<File> {
    let file = open_literal(path, false)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || is_link(&metadata) {
        return Err(invalid("Expected a literal regular file."));
    }
    Ok(file)
}

/// Opens a directory handle for validating listings and replacement destinations.
pub(super) fn open_directory(path: &Path) -> io::Result<File> {
    let directory = open_literal(path, true)?;
    let metadata = directory.metadata()?;
    if !metadata.is_dir() || is_link(&metadata) {
        return Err(invalid("Expected a literal directory."));
    }
    Ok(directory)
}

/// Follows each Unix component through its opened, non-symlink parent.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn open_literal(path: &Path, directory: bool) -> io::Result<File> {
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::path::Component;

    let mut parts = path.components().peekable();
    if parts.next() != Some(Component::RootDir) {
        return Err(invalid("Expected an absolute workspace file path."));
    }
    let mut parent = File::open("/")?;
    while let Some(part) = parts.next() {
        let Component::Normal(name) = part else {
            return Err(invalid("Expected a literal workspace file path."));
        };
        let name = native_name(name)?;
        let kind = if directory || parts.peek().is_some() {
            libc::O_DIRECTORY
        } else {
            libc::O_NONBLOCK
        };
        let flags = libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | kind;
        // The parent descriptor and the terminated name remain valid for openat.
        let descriptor = unsafe { libc::openat(parent.as_raw_fd(), name.as_ptr(), flags) };
        if descriptor < 0 {
            return Err(io::Error::last_os_error());
        }
        // A successful openat returns an owned descriptor.
        parent = unsafe { File::from_raw_fd(descriptor) };
    }
    Ok(parent)
}

/// Verifies a Windows file or directory using the final path of its opened handle.
#[cfg(windows)]
fn open_literal(path: &Path, directory: bool) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
        GetFinalPathNameByHandleW,
    };

    use crate::paths::{lexical_absolute, literal_directory, same_path};

    if directory {
        literal_directory(path)?;
    } else {
        literal_directory(
            path.parent()
                .ok_or_else(|| invalid("Expected a file parent."))?,
        )?;
    }
    let mut options = std::fs::OpenOptions::new();
    if directory {
        options.access_mode(FILE_READ_ATTRIBUTES);
    } else {
        options.read(true);
    }
    let file = options
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    let mut resolved = vec![0u16; 32_768];
    // The buffer has the given capacity and the file handle remains open.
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
            "The workspace entry resolves outside its literal path.",
        ));
    }
    Ok(file)
}

/// Fails explicitly on targets without anchored file support.
#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn open_literal(_: &Path, _: bool) -> io::Result<File> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "Native file reads are unavailable on this platform.",
    ))
}

/// Creates the save temporary exclusively in the directory that will publish it.
pub(super) fn create_temporary(parent: &File, path: &Path) -> io::Result<File> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use std::os::fd::{AsRawFd, FromRawFd};
        let name = file_name(path)?;
        let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC;
        // The same verified parent handle is used for creation and publication.
        let descriptor = unsafe { libc::openat(parent.as_raw_fd(), name.as_ptr(), flags, 0o600) };
        if descriptor < 0 {
            return Err(io::Error::last_os_error());
        }
        // A successful openat returns an owned descriptor.
        Ok(unsafe { File::from_raw_fd(descriptor) })
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = parent;
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
    }
}

/// Publishes complete bytes with a single rename in the verified parent directory.
pub(super) fn replace(parent: &File, temporary: &Path, destination: &Path) -> io::Result<()> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use std::os::fd::AsRawFd;
        let from = file_name(temporary)?;
        let to = file_name(destination)?;
        let parent = parent.as_raw_fd();
        // Both names are terminated and relative to the same open directory.
        if unsafe { libc::renameat(parent, from.as_ptr(), parent, to.as_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = parent;
        std::fs::rename(temporary, destination)
    }
}

/// Cleans only the staged save, even if its parent was renamed during the operation.
pub(super) fn remove_temporary(parent: &File, path: &Path) -> io::Result<()> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use std::os::fd::AsRawFd;
        let name = file_name(path)?;
        // A leaf unlink does not follow the final entry if it has been replaced by a link.
        if unsafe { libc::unlinkat(parent.as_raw_fd(), name.as_ptr(), 0) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = parent;
        std::fs::remove_file(path)
    }
}

/// Renames a file, folder or link without replacing an entry created concurrently.
pub(super) fn move_entry(
    from_parent: &File,
    from: &Path,
    to_parent: &File,
    to: &Path,
) -> io::Result<()> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use std::os::fd::AsRawFd;
        let from = file_name(from)?;
        let to = file_name(to)?;
        let from_parent = from_parent.as_raw_fd();
        let to_parent = to_parent.as_raw_fd();
        #[cfg(target_os = "linux")]
        {
            crate::linux_rename::rename(from_parent, &from, to_parent, &to)
        }
        #[cfg(target_os = "macos")]
        {
            // Both parents and terminated leaf names remain live throughout the rename.
            let result = unsafe {
                libc::renameatx_np(
                    from_parent,
                    from.as_ptr(),
                    to_parent,
                    to.as_ptr(),
                    libc::RENAME_EXCL,
                )
            };
            if result != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }
    }
    #[cfg(windows)]
    {
        let _ = (from_parent, to_parent);
        paths::rename_windows_once(from, to)
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        let _ = (from_parent, from, to_parent, to);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Exclusive entry moves are unavailable.",
        ))
    }
}

/// Preserves ownership and permission bits before publishing the replacement.
pub(super) fn preserve_permissions(file: &File, source: &Metadata) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let target = file.metadata()?;
        if source.uid() != target.uid() || source.gid() != target.gid() {
            std::os::unix::fs::fchown(file, Some(source.uid()), Some(source.gid()))?;
        }
        file.set_permissions(std::fs::Permissions::from_mode(source.mode() & 0o777))
    }
    #[cfg(not(unix))]
    file.set_permissions(source.permissions())
}

/// Checks the source's write permission in addition to the logical link grant.
pub(super) fn writable(path: &Path, metadata: &Metadata) -> bool {
    if metadata.permissions().readonly() {
        return false;
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let Ok(path) = native_name(path.as_os_str()) else {
            return false;
        };
        // The converted pathname is valid until the access check returns.
        unsafe { libc::access(path.as_ptr(), libc::W_OK) == 0 }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = path;
        true
    }
}

/// Extracts one terminated pathname component for the relative Unix syscalls.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn file_name(path: &Path) -> io::Result<std::ffi::CString> {
    native_name(
        path.file_name()
            .ok_or_else(|| invalid("Expected a file name."))?,
    )
}

/// Converts a native POSIX name without requiring the filesystem to use UTF-8.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn native_name(name: &std::ffi::OsStr) -> io::Result<std::ffi::CString> {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::CString::new(name.as_bytes()).map_err(|_| invalid("Invalid workspace file name."))
}
