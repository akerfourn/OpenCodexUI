use std::ffi::CStr;
use std::fs::File;
use std::io;
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, FromRawFd, RawFd};

/// Moves a literal entry using the filesystem's exclusive rename when available.
pub(crate) fn rename(
    from_parent: RawFd,
    from: &CStr,
    to_parent: RawFd,
    to: &CStr,
) -> io::Result<()> {
    // Both parent descriptors and terminated names remain valid for the syscall.
    let result = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            from_parent,
            from.as_ptr(),
            to_parent,
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if result == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    if !matches!(
        error.raw_os_error(),
        Some(libc::EINVAL | libc::ENOSYS | libc::EOPNOTSUPP)
    ) {
        return Err(error);
    }
    rename_into_reservation(from_parent, from, to_parent, to)
}

/// Claims the destination before renaming on filesystems such as WSL's Windows mount.
fn rename_into_reservation(
    from_parent: RawFd,
    from: &CStr,
    to_parent: RawFd,
    to: &CStr,
) -> io::Result<()> {
    let original = stat(from_parent, from, libc::AT_SYMLINK_NOFOLLOW)?;
    let directory = original.st_mode & libc::S_IFMT == libc::S_IFDIR;
    let mut reservation = Reservation::create(to_parent, to, directory)?;
    if !same_entry(
        &original,
        &stat(from_parent, from, libc::AT_SYMLINK_NOFOLLOW)?,
    ) || !reservation.is_ours()?
    {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "The entry changed during the rename.",
        ));
    }
    // The destination is still the freshly reserved name, and both parent descriptors are pinned.
    if unsafe { libc::renameat(from_parent, from.as_ptr(), to_parent, to.as_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    reservation.published = true;
    Ok(())
}

struct Reservation<'a> {
    parent: RawFd,
    name: &'a CStr,
    descriptor: File,
    original: libc::stat,
    directory: bool,
    published: bool,
}

impl<'a> Reservation<'a> {
    /// Creates an empty leaf of the required kind, failing if the name already exists.
    fn create(parent: RawFd, name: &'a CStr, directory: bool) -> io::Result<Self> {
        let flags = libc::O_NOFOLLOW | libc::O_CLOEXEC;
        let descriptor = if directory {
            // mkdirat reserves this single directory entry exclusively.
            if unsafe { libc::mkdirat(parent, name.as_ptr(), 0o700) } != 0 {
                return Err(io::Error::last_os_error());
            }
            // O_PATH keeps the newly reserved directory alive while checking its identity.
            unsafe {
                libc::openat(
                    parent,
                    name.as_ptr(),
                    flags | libc::O_PATH | libc::O_DIRECTORY,
                )
            }
        } else {
            // Exclusive creation refuses files, directories and dangling links alike.
            unsafe {
                libc::openat(
                    parent,
                    name.as_ptr(),
                    flags | libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
                    0o600,
                )
            }
        };
        if descriptor < 0 {
            return Err(io::Error::last_os_error());
        }
        // A successful openat returns an owned descriptor.
        let descriptor = unsafe { File::from_raw_fd(descriptor) };
        let original = stat(descriptor.as_raw_fd(), c"", libc::AT_EMPTY_PATH)?;
        Ok(Self {
            parent,
            name,
            descriptor,
            original,
            directory,
            published: false,
        })
    }

    /// Refuses a reservation that another process replaced or modified.
    fn is_ours(&self) -> io::Result<bool> {
        let observed = stat(self.parent, self.name, libc::AT_SYMLINK_NOFOLLOW)?;
        let held = stat(self.descriptor.as_raw_fd(), c"", libc::AT_EMPTY_PATH)?;
        Ok(same_entry(&self.original, &observed) && same_entry(&self.original, &held))
    }
}

impl Drop for Reservation<'_> {
    /// Unlinks only our own empty reservation when publication did not complete.
    fn drop(&mut self) {
        if !self.published && self.is_ours().unwrap_or(false) {
            let flags = if self.directory {
                libc::AT_REMOVEDIR
            } else {
                0
            };
            // The checked placeholder is still held by descriptor and the name has no parent hop.
            if unsafe { libc::unlinkat(self.parent, self.name.as_ptr(), flags) } != 0 {
                eprintln!(
                    "Unable to remove the reserved file operation name: {}",
                    io::Error::last_os_error()
                );
            }
        }
    }
}

/// Reads an anchored leaf or a held file's metadata without following a symbolic link.
fn stat(directory: RawFd, name: &CStr, flags: i32) -> io::Result<libc::stat> {
    let mut metadata = MaybeUninit::uninit();
    // fstatat initializes the provided storage only when it succeeds.
    if unsafe { libc::fstatat(directory, name.as_ptr(), metadata.as_mut_ptr(), flags) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { metadata.assume_init() })
}

/// Detects leaf identity changes and writes made to a claimed placeholder.
fn same_entry(left: &libc::stat, right: &libc::stat) -> bool {
    left.st_dev == right.st_dev
        && left.st_ino == right.st_ino
        && left.st_mode == right.st_mode
        && left.st_size == right.st_size
        && left.st_mtime == right.st_mtime
        && left.st_mtime_nsec == right.st_mtime_nsec
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn test_reserved_rename_should_refuse_an_existing_directory_and_move_to_a_free_name() {
        let directory =
            std::env::temp_dir().join(format!("opencodex-rename-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&directory).unwrap();
        let parent = File::open(&directory).unwrap();
        let fd = parent.as_raw_fd();
        fs::create_dir(directory.join("original")).unwrap();
        fs::write(directory.join("original/document"), "preserved").unwrap();
        fs::create_dir(directory.join("existing")).unwrap();
        let collision = rename_into_reservation(fd, c"original", fd, c"existing").unwrap_err();
        assert_eq!(collision.kind(), io::ErrorKind::AlreadyExists);
        rename_into_reservation(fd, c"original", fd, c"published").unwrap();
        assert!(directory.join("existing").is_dir());
        assert!(!directory.join("original").exists());
        assert_eq!(
            fs::read_to_string(directory.join("published/document")).unwrap(),
            "preserved"
        );
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn test_reservation_cleanup_should_preserve_a_changed_destination() {
        let directory =
            std::env::temp_dir().join(format!("opencodex-claim-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&directory).unwrap();
        let parent = File::open(&directory).unwrap();
        let claim = Reservation::create(parent.as_raw_fd(), c"claimed", false).unwrap();
        fs::write(directory.join("claimed"), "another writer").unwrap();
        assert!(!claim.is_ours().unwrap());
        drop(claim);
        assert_eq!(
            fs::read_to_string(directory.join("claimed")).unwrap(),
            "another writer"
        );
        fs::remove_dir_all(directory).unwrap();
    }
}
