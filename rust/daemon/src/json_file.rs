use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;

static NEXT_TEMPORARY: AtomicU64 = AtomicU64::new(0);

/// Keeps an application document in the same format used by older desktop versions.
pub(crate) struct JsonFile {
    path: PathBuf,
}

impl JsonFile {
    /// Creates a document handle rooted in the selected application profile.
    pub fn new(directory: &Path, file_name: &str) -> Self {
        Self {
            path: directory.join(file_name),
        }
    }

    /// Loads saved JSON, allowing the caller to recover defaults for absent or unreadable data.
    pub fn read(&self) -> Option<Value> {
        self.read_checked().ok().flatten()
    }

    /// Distinguishes an absent document from data that could not be read or decoded.
    pub fn read_checked(&self) -> io::Result<Option<Value>> {
        match fs::read(&self.path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(io::Error::other),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Opens a persistent sibling lock shared across native instances.
    pub fn open_lock(&self) -> io::Result<File> {
        let name = self.path.with_extension("lock");
        if crate::native_directory::metadata(&name)?
            .is_some_and(|entry| !entry.is_file() || crate::native_git_worktrees::is_link(&entry))
        {
            return Err(crate::application_wire::invalid(
                "Expected a literal profile lock.",
            ));
        }
        fs::create_dir_all(name.parent().expect("profile lock has a parent"))?;
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(name)
    }

    /// Replaces a document only after its complete new content is on disk.
    pub fn write(&self, value: &Value) -> io::Result<()> {
        self.write_json(value, false)
    }

    /// Writes credentials with owner-only permissions on POSIX before publishing any bytes.
    pub fn write_private(&self, value: &Value) -> io::Result<()> {
        self.write_json(value, true)
    }

    /// Applies the document's permissions before serializing it into the temporary file.
    fn write_json(&self, value: &Value, private: bool) -> io::Result<()> {
        self.replace(
            |file| {
                if private {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        file.set_permissions(fs::Permissions::from_mode(0o600))?;
                    }
                }
                serde_json::to_writer_pretty(&mut *file, value)?;
                file.write_all(b"\n")
            },
            |temporary| fs::rename(temporary, &self.path),
        )
    }

    /// Preserves the raw Markdown format of an older profile document.
    pub fn write_text(&self, text: &str) -> io::Result<()> {
        self.replace(
            |file| file.write_all(text.as_bytes()),
            |temporary| fs::rename(temporary, &self.path),
        )
    }

    /// Publishes an edited document after checking again for concurrent external changes.
    pub fn write_text_checked(
        &self,
        text: &str,
        replacing: bool,
        verify: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        self.replace(
            |file| file.write_all(text.as_bytes()),
            |temporary| {
                verify()?;
                if replacing {
                    fs::rename(temporary, &self.path)
                } else {
                    crate::native_directory::rename_entry_once(temporary, &self.path)
                }
            },
        )
    }

    /// Writes and syncs a sibling temporary file before running the caller's publication check.
    pub(crate) fn replace(
        &self,
        write: impl FnOnce(&mut File) -> io::Result<()>,
        publish: impl FnOnce(&Path) -> io::Result<()>,
    ) -> io::Result<()> {
        let directory = self.path.parent().expect("profile document has a parent");
        fs::create_dir_all(directory)?;
        let prefix = format!(
            ".{}.{}",
            self.path
                .file_name()
                .expect("profile document has a name")
                .to_string_lossy(),
            std::process::id()
        );
        let (temporary, mut file) = loop {
            let index = NEXT_TEMPORARY.fetch_add(1, Ordering::Relaxed);
            let candidate = directory.join(format!("{prefix}.{index}.tmp"));
            match OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&candidate)
            {
                Ok(file) => break (candidate, file),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        };
        let written = write(&mut file).and_then(|()| file.sync_all());
        drop(file);
        let replaced = written.and_then(|()| publish(&temporary));
        if replaced.is_err() {
            let _ = fs::remove_file(temporary);
        }
        replaced
    }
}
