use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::inference::{DECODER, ENCODER};
use crate::application_wire::invalid;
use crate::json_file::JsonFile;

const CONFIG_FILES: [&str; 5] = [
    "config.json",
    "generation_config.json",
    "tokenizer.json",
    "tokenizer_config.json",
    "preprocessor_config.json",
];
const MAX_FILE_BYTES: u64 = 400 * 1024 * 1024;
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(10 * 60);

static CATALOGUE: LazyLock<BTreeMap<String, Model>> = LazyLock::new(|| {
    serde_json::from_str(include_str!(
        "../../../../packages/opencodex-protocol/src/dictationModels.json"
    ))
    .expect("a valid pinned Whisper catalogue")
});

#[derive(Deserialize)]
pub(super) struct Model {
    repository: String,
    revision: String,
    weights: BTreeMap<String, String>,
}

/// Keeps model files and installation metadata compatible with the legacy desktop worker.
pub(super) struct Storage {
    root: PathBuf,
    marker: JsonFile,
}

impl Storage {
    /// Resolves the model under the selected application's profile, independent of chat source.
    pub fn from_open(options: &Value) -> io::Result<Self> {
        let profile = options["userDataPath"]
            .as_str()
            .map(Path::new)
            .filter(|path| path.is_absolute())
            .ok_or_else(|| invalid("Expected an absolute application data path."))?;
        let root = profile.join("dictation");
        let marker = JsonFile::new(&root, "installed.json");
        Ok(Self { root, marker })
    }

    /// Reads the authoritative marker, allowing the Node backend to have installed the model.
    pub fn installed(&self) -> io::Result<Option<String>> {
        self.ensure_literal_root()?;
        if crate::native_directory::metadata(&self.root.join("installed.json"))?.is_some_and(
            |entry| {
                !entry.is_file()
                    || crate::native_git_worktrees::is_link(&entry)
                    || entry.len() > 4096
            },
        ) {
            return Err(invalid("The dictation model marker is invalid."));
        }
        let value = self.marker.read_checked()?.unwrap_or(Value::Null);
        let id = value["modelId"].as_str().unwrap_or_default();
        Ok(CATALOGUE
            .get(id)
            .filter(|model| value["revision"] == model.revision)
            .map(|_| id.to_owned()))
    }

    /// Prevents another Rust daemon using this profile from changing files during an operation.
    pub fn lock(&self) -> io::Result<File> {
        self.ensure_literal_root()?;
        let lock = self.marker.open_lock()?;
        lock.try_lock().map_err(|error| match error {
            std::fs::TryLockError::WouldBlock => io::Error::other("Dictation is busy."),
            std::fs::TryLockError::Error(error) => error,
        })?;
        Ok(lock)
    }

    /// Returns only the known model child under the profile directory.
    pub fn directory(&self) -> PathBuf {
        self.root.join("model")
    }

    /// Removes files in the managed model directory and removes its installation proof first.
    pub fn remove(&self) -> io::Result<()> {
        self.ensure_literal_root()?;
        let directory = self.directory();
        let metadata = crate::native_directory::metadata(&directory)?;
        if metadata
            .as_ref()
            .is_some_and(|entry| !entry.is_dir() || crate::native_git_worktrees::is_link(entry))
        {
            return Err(invalid("Expected a literal dictation model directory."));
        }
        match fs::remove_file(self.root.join("installed.json")) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        if metadata.is_some() {
            fs::remove_dir_all(directory)?;
        }
        Ok(())
    }

    /// Publishes an installation only after the inference worker has loaded both weight files.
    pub fn publish(&self, id: &str) -> io::Result<()> {
        self.marker
            .write(&json!({"modelId": id, "revision": get(id)?.revision}))
    }

    /// Rejects profile redirects inside the managed model subtree.
    fn ensure_literal_root(&self) -> io::Result<()> {
        if crate::native_directory::metadata(&self.root)?
            .is_some_and(|entry| !entry.is_dir() || crate::native_git_worktrees::is_link(&entry))
        {
            return Err(invalid("Expected a literal dictation directory."));
        }
        Ok(())
    }
}

/// Resolves only model identifiers recorded in the shared application catalogue.
pub(super) fn get(id: &str) -> io::Result<&'static Model> {
    CATALOGUE
        .get(id)
        .ok_or_else(|| invalid("Unknown dictation model."))
}

/// Checks that inference has all of its expected, locally stored files.
pub(super) fn check_files(directory: &Path) -> io::Result<()> {
    for folder in [directory, &directory.join("onnx")] {
        crate::native_git_worktrees::literal_directory(folder)?;
    }
    for name in CONFIG_FILES.into_iter().chain([DECODER, ENCODER]) {
        let entry = fs::symlink_metadata(directory.join(name))?;
        if !entry.is_file()
            || crate::native_git_worktrees::is_link(&entry)
            || !(1..=MAX_FILE_BYTES).contains(&entry.len())
        {
            return Err(invalid("The dictation model files are invalid."));
        }
    }
    Ok(())
}

/// Downloads exactly the pinned files and verifies weights before loading any inference session.
pub(super) fn download(
    id: &str,
    directory: &Path,
    mut progress: impl FnMut(u8) -> io::Result<()>,
) -> io::Result<()> {
    let model = get(id)?;
    let agent = ureq::Agent::config_builder()
        .https_only(true)
        .timeout_global(Some(DOWNLOAD_TIMEOUT))
        .max_redirects(6)
        .http_status_as_error(false)
        .build()
        .new_agent();
    fs::create_dir(directory.join("onnx"))?;
    let count = CONFIG_FILES.len() + 2;
    for (index, name) in CONFIG_FILES
        .into_iter()
        .chain([DECODER, ENCODER])
        .enumerate()
    {
        let mut last = None;
        download_file(&agent, model, directory, name, |fraction| {
            let percent = ((index as f64 + fraction) / count as f64 * 95.0).floor() as u8;
            if last != Some(percent) {
                last = Some(percent);
                progress(percent)?;
            }
            Ok(())
        })?;
    }
    Ok(())
}

/// Streams one public file into an exclusive temporary file with a bounded byte count.
fn download_file(
    agent: &ureq::Agent,
    model: &Model,
    directory: &Path,
    name: &str,
    mut progress: impl FnMut(f64) -> io::Result<()>,
) -> io::Result<()> {
    let url = format!(
        "https://huggingface.co/{}/resolve/{}/{name}",
        model.repository, model.revision
    );
    let mut response = agent
        .get(url)
        .header("User-Agent", "OpenCodexUI")
        .call()
        .map_err(|_| io::Error::other(format!("Download failed: {name}")))?;
    if !response.status().is_success() {
        return Err(io::Error::other(format!(
            "Download failed ({}): {name}",
            response.status().as_u16()
        )));
    }
    let total = response
        .headers()
        .get("content-length")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|total| *total > 0);
    let target = directory.join(name);
    let part = directory.join(format!("{name}.part"));
    let mut output = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&part)?;
    let mut reader = response
        .body_mut()
        .with_config()
        .limit(MAX_FILE_BYTES)
        .reader();
    let mut hash = Sha256::new();
    let mut received = 0;
    let mut buffer = [0; 32 * 1024];
    loop {
        let count = reader
            .read(&mut buffer)
            .map_err(|_| io::Error::other(format!("Download interrupted: {name}")))?;
        if count == 0 {
            break;
        }
        let chunk = &buffer[..count];
        output.write_all(chunk)?;
        hash.update(chunk);
        received += count as u64;
        progress(total.map_or(0.0, |total| (received as f64 / total as f64).min(1.0)))?;
    }
    if received == 0 || total.is_some_and(|total| total != received) {
        return Err(io::Error::other(format!("Incomplete model file: {name}")));
    }
    if let Some(expected) = model.weights.get(name)
        && format!("{:x}", hash.finalize()) != *expected
    {
        return Err(io::Error::other(format!("Model checksum mismatch: {name}")));
    }
    output.sync_all()?;
    drop(output);
    fs::rename(part, target)
}
