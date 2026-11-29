use std::fs::{self, OpenOptions};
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
        fs::read(&self.path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
    }

    /// Replaces a document only after its complete new content is on disk.
    pub fn write(&self, value: &Value) -> io::Result<()> {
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
        let written = (|| {
            serde_json::to_writer_pretty(&mut file, value)?;
            file.write_all(b"\n")?;
            file.sync_all()
        })();
        drop(file);
        let replaced = written.and_then(|()| fs::rename(&temporary, &self.path));
        if replaced.is_err() {
            let _ = fs::remove_file(temporary);
        }
        replaced
    }
}
