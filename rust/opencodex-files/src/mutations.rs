use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use uuid::Uuid;

use crate::paths::{self, is_link};

use super::access::{Tree, components, contains, equal};
use super::{Failure, FileResult, platform};

const MAX_ENTRIES: usize = 10_000;
const MAX_COPY_BYTES: u64 = 256 * 1024 * 1024;

/// Operates on the named leaf, including a link itself, in a verified worktree.
pub(super) fn execute(
    tree: &Tree,
    relative: &str,
    request: &Value,
    method: &str,
    verify_workspace: impl Fn() -> FileResult<()>,
) -> FileResult<Value> {
    if components(relative)?.is_empty() || relative.ends_with('/') {
        return Err(Failure::new(
            "invalidPath",
            "The workspace root cannot be copied, renamed or deleted.",
        ));
    }
    let (parent, name) = relative.rsplit_once('/').unwrap_or(("", relative));
    let copying = method == "workspaceFiles.copy";
    let source = Directory::resolve(tree, parent, !copying)?;
    let from = source.path.join(name);
    let entry = fs::symlink_metadata(&from)?;
    require_supported(&entry)?;
    let identity = paths::file_id(&from, &entry)?;
    let verify_source = || {
        verify_workspace()?;
        tree.verify_root()?;
        source.verify(tree, !copying)?;
        verify_identity(&from, identity)
    };

    if method == "workspaceFiles.delete" {
        remove(&source, &from, identity, verify_source)?;
        return Ok(json!({"path":relative}));
    }
    let new_name = entry_name(&request["name"])?;
    let directory = if copying {
        request["destinationPath"].as_str().ok_or_else(|| {
            Failure::new("invalidPath", "Expected a workspace-relative destination.")
        })?
    } else {
        parent
    };
    let destination = Directory::resolve(tree, directory, true)?;
    let to = destination.path.join(new_name);
    if !is_link(&entry) && entry.is_dir() && contains(&from.canonicalize()?, &to) {
        return Err(Failure::new(
            "invalidPath",
            "A folder cannot be copied or moved into itself.",
        ));
    }
    if paths::metadata(&to)?.is_some() {
        return Err(Failure::new(
            "alreadyExists",
            "An entry with this name already exists.",
        ));
    }
    if copying {
        duplicate(&from, &destination, &to, || {
            verify_source()?;
            destination.verify(tree, true)
        })?;
    } else {
        verify_source()?;
        destination.verify(tree, true)?;
        platform::move_entry(&source.handle, &from, &destination.handle, &to)?;
    }
    let result_path = [directory, new_name]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("/");
    Ok(json!({"path":result_path}))
}

/// Applies the same portable entry-name rules on all hosts.
fn entry_name(name: &Value) -> FileResult<&str> {
    let invalid = || {
        Failure::new(
            "invalidPath",
            "Expected a valid single file or folder name.",
        )
    };
    let name = name.as_str().ok_or_else(invalid)?;
    let device = name
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let reserved_device = matches!(device.as_str(), "con" | "prn" | "aux" | "nul")
        || matches!(
            device.as_bytes(),
            [b'c', b'o', b'm', b'1'..=b'9'] | [b'l', b'p', b't', b'1'..=b'9']
        );
    if name.is_empty()
        || name.ends_with(['.', ' '])
        || reserved_device
        || name
            .chars()
            .any(|character| character <= '\u{001f}' || "\\/<>:\"|?*".contains(character))
    {
        return Err(invalid());
    }
    Ok(name)
}

struct Directory {
    relative: String,
    path: PathBuf,
    handle: File,
    identity: platform::Identity,
}

impl Directory {
    /// Captures the physical parent using the grants that authorize it.
    fn resolve(tree: &Tree, relative: &str, writable: bool) -> FileResult<Self> {
        let directory = tree.resolve(relative, false)?;
        if !directory.metadata.is_dir() {
            return Err(Failure::new(
                "invalidPath",
                "The destination must be a directory.",
            ));
        }
        if writable
            && (directory.read_only || !platform::writable(&directory.path, &directory.metadata))
        {
            return Err(Failure::new(
                "readOnly",
                "The parent directory is read-only.",
            ));
        }
        let handle = platform::open_directory(&directory.path)?;
        let identity = platform::identity(&handle, &handle.metadata()?)?;
        Ok(Self {
            relative: relative.into(),
            path: directory.path,
            handle,
            identity,
        })
    }

    /// Refuses to publish into a parent that changed identity or lost its permission.
    fn verify(&self, tree: &Tree, writable: bool) -> FileResult<()> {
        let current = Self::resolve(tree, &self.relative, writable)?;
        if self.identity != current.identity || !equal(&self.path, &current.path) {
            return Err(Failure::new(
                "conflict",
                "The parent directory changed during the operation.",
            ));
        }
        Ok(())
    }
}

/// Confirms a name still refers to the same entry without following its final link.
fn verify_identity(path: &Path, identity: (u64, u64)) -> FileResult<()> {
    if paths::file_id(path, &fs::symlink_metadata(path)?)? != identity {
        return Err(Failure::new(
            "conflict",
            "The file or folder was replaced during the operation.",
        ));
    }
    Ok(())
}

/// Stages complete copies beside the destination and atomically publishes the reviewed name.
fn duplicate(
    source: &Path,
    destination: &Directory,
    to: &Path,
    verify: impl Fn() -> FileResult<()>,
) -> FileResult<()> {
    verify()?;
    let staging = Staging::new(&destination.path, "copy")?;
    let copy = staging.path.join("entry");
    let mut remaining = MAX_COPY_BYTES;
    walk(source, |path, relative, metadata| {
        let to = under(&copy, relative);
        if is_link(metadata) {
            copy_link(path, &to, metadata)?;
        } else if metadata.is_dir() {
            fs::create_dir(&to)?;
        } else {
            copy_file(path, &to, &mut remaining)?;
        }
        Ok(())
    })?;
    verify()?;
    staging.verify()?;
    platform::move_entry(&staging.handle, &copy, &destination.handle, to)?;
    Ok(())
}

/// Copies at most the remaining budget and preserves the source file's permission bits.
fn copy_file(path: &Path, to: &Path, remaining: &mut u64) -> FileResult<()> {
    let mut source = platform::open_file(path)?;
    let before = source.metadata()?;
    if before.len() > *remaining {
        return Err(copy_limit());
    }
    let mut target = OpenOptions::new().write(true).create_new(true).open(to)?;
    let copied = io::copy(&mut (&mut source).take(*remaining + 1), &mut target)?;
    if copied > *remaining {
        return Err(copy_limit());
    }
    let after = source.metadata()?;
    if before.len() != after.len()
        || before.modified()? != after.modified()?
        || copied != before.len()
    {
        return Err(Failure::new("conflict", "A file changed during the copy."));
    }
    target.set_permissions(before.permissions())?;
    target.sync_all()?;
    *remaining -= copied;
    Ok(())
}

/// Keeps the target text of a link without reading or copying any of its destination bytes.
fn copy_link(path: &Path, to: &Path, metadata: &Metadata) -> io::Result<()> {
    let destination = fs::read_link(path)?;
    #[cfg(unix)]
    {
        let _ = metadata;
        std::os::unix::fs::symlink(destination, to)
    }
    #[cfg(windows)]
    {
        if directory_link(metadata) {
            std::os::windows::fs::symlink_dir(destination, to)
        } else {
            std::os::windows::fs::symlink_file(destination, to)
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (destination, to, metadata);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Symbolic link copies are unavailable.",
        ))
    }
}

/// Stages the exact entry before unlinking it, so cleanup never recurses into a replacement name.
fn remove(
    source: &Directory,
    from: &Path,
    identity: (u64, u64),
    verify: impl Fn() -> FileResult<()>,
) -> FileResult<()> {
    walk(from, |_, _, _| Ok(()))?;
    verify()?;
    let mut staging = Staging::new(&source.path, "delete")?;
    let removed = staging.path.join("entry");
    verify()?;
    platform::move_entry(&source.handle, from, &staging.handle, &removed)?;
    let reviewed =
        verify_identity(&removed, identity).and_then(|()| walk(&removed, |_, _, _| Ok(())));
    if let Err(error) = reviewed {
        if let Err(restore) = platform::move_entry(&staging.handle, &removed, &source.handle, from)
        {
            return Err(staging.retain(restore));
        }
        return Err(error);
    }
    if let Err(error) = remove_entry(&removed) {
        return Err(staging.retain(error));
    }
    Ok(())
}

/// Unlinks a directory link itself, including Windows junctions.
fn remove_entry(path: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if is_link(&metadata) {
        #[cfg(windows)]
        if directory_link(&metadata) {
            return fs::remove_dir(path);
        }
        fs::remove_file(path)
    } else if metadata.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

#[cfg(windows)]
/// Distinguishes directory reparse points without opening the target.
fn directory_link(metadata: &Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY;
    metadata.file_attributes() & FILE_ATTRIBUTE_DIRECTORY != 0
}

/// Preflights or copies at most 10,000 entries without traversing links.
fn walk(
    root: &Path,
    mut visit: impl FnMut(&Path, &Path, &Metadata) -> FileResult<()>,
) -> FileResult<()> {
    let mut pending = vec![PathBuf::new()];
    let mut visited = 0;
    while let Some(relative) = pending.pop() {
        visited += 1;
        let path = under(root, &relative);
        let entry = fs::symlink_metadata(&path)?;
        require_supported(&entry)?;
        visit(&path, &relative, &entry)?;
        if !is_link(&entry) && entry.is_dir() {
            let directory = platform::open_directory(&path)?;
            let identity = platform::identity(&directory, &directory.metadata()?)?;
            for child in fs::read_dir(&path)? {
                if visited + pending.len() == MAX_ENTRIES {
                    return Err(Failure::new(
                        "operationLimit",
                        "Maximum operation size: 10,000 entries.",
                    ));
                }
                pending.push(relative.join(child?.file_name()));
            }
            let current = platform::open_directory(&path)?;
            if identity != platform::identity(&current, &current.metadata()?)? {
                return Err(Failure::new(
                    "conflict",
                    "A folder changed during the operation.",
                ));
            }
        }
    }
    Ok(())
}

/// Keeps the root's literal spelling when visiting the empty relative root entry.
fn under(root: &Path, relative: &Path) -> PathBuf {
    if relative.as_os_str().is_empty() {
        return root.to_owned();
    }
    root.join(relative)
}

/// Refuses devices, sockets and other special entries before mutation.
fn require_supported(metadata: &Metadata) -> FileResult<()> {
    if !is_link(metadata) && !metadata.is_file() && !metadata.is_dir() {
        return Err(Failure::new(
            "unsupported",
            "Special filesystem entries are not supported.",
        ));
    }
    Ok(())
}

/// Returns the same bounded-copy failure whether the size is known or the file grows.
fn copy_limit() -> Failure {
    Failure::new("operationLimit", "Maximum copy size: 256 MiB.")
}

struct Staging {
    path: PathBuf,
    handle: File,
    identity: platform::Identity,
    retained: bool,
}

impl Staging {
    /// Creates an isolated sibling for operations whose final rename must stay on the same volume.
    fn new(parent: &Path, operation: &str) -> FileResult<Self> {
        let path = parent.join(format!(".opencodex-{operation}-{}", Uuid::new_v4()));
        let builder = fs::DirBuilder::new();
        #[cfg(unix)]
        let builder = {
            use std::os::unix::fs::DirBuilderExt;
            let mut builder = builder;
            builder.mode(0o700);
            builder
        };
        builder.create(&path)?;
        let handle = platform::open_directory(&path)?;
        let identity = platform::identity(&handle, &handle.metadata()?)?;
        Ok(Self {
            path,
            handle,
            identity,
            retained: false,
        })
    }

    /// Checks the staging directory before moving, removing, or rolling back its contents.
    fn verify(&self) -> FileResult<()> {
        let opened = platform::open_directory(&self.path)?;
        if platform::identity(&opened, &opened.metadata()?)? != self.identity {
            return Err(Failure::new(
                "conflict",
                "The temporary operation directory changed.",
            ));
        }
        Ok(())
    }

    /// Keeps any remaining data available if an irreversible cleanup fails.
    fn retain(&mut self, error: io::Error) -> Failure {
        self.retained = true;
        Failure::new(
            "inaccessible",
            &format!("{error} Remaining entries are in {}.", self.path.display()),
        )
    }
}

impl Drop for Staging {
    /// Removes only the staging directory originally created for this operation.
    fn drop(&mut self) {
        if !self.retained
            && self.verify().is_ok()
            && let Err(error) = fs::remove_dir_all(&self.path)
        {
            eprintln!("Unable to remove a workspace operation temporary: {error}");
        }
    }
}
