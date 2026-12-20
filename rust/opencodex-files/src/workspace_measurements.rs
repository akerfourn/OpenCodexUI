use std::collections::{BTreeSet, HashSet};
use std::fs::{self, Metadata};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::paths::{file_id, is_link, literal_directory};
use crate::{FileResult, invalid, required};

const ENTRY_LIMIT: usize = 100_000;
const SCAN_LIMIT: Duration = Duration::from_secs(20);
const MAX_EXACT_BYTES: u64 = 9_007_199_254_740_991;

/// Measurements in the format expected by the desktop and its compatibility backend.
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiskUsage {
    pub logical_bytes: u64,
    pub allocated_bytes: Option<u64>,
    pub file_count: usize,
    pub skipped_links: usize,
    pub unreadable_entries: usize,
    pub complete: bool,
    pub limit_reached: bool,
}

/// Runs a backend-owned observation on the filesystem of the compiled helper.
pub(crate) fn execute(request: &Value) -> FileResult<Value> {
    let root = Path::new(required(request, "path")?);
    match required(request, "type")? {
        "workspaceDiskUsage" => Ok(json!(disk_usage(root)?)),
        "workspaceChanges" => {
            let paths = request["paths"]
                .as_array()
                .ok_or_else(|| invalid("Expected a complete worktree file inventory."))?;
            if paths.len() > ENTRY_LIMIT {
                return Err(invalid("Workspace file inventory exceeds the supported size.").into());
            }
            let paths = paths
                .iter()
                .map(|path| {
                    path.as_str()
                        .ok_or_else(|| invalid("Invalid worktree file inventory."))
                })
                .collect::<io::Result<Vec<_>>>()?;
            Ok(json!(change_fingerprint(root, &paths)?))
        }
        _ => Err(invalid("Unknown workspace measurement.").into()),
    }
}

/// Counts each physical file once without walking links, Git metadata or other filesystems.
pub fn disk_usage(root: &Path) -> io::Result<DiskUsage> {
    literal_directory(root)?;
    let root_identity = file_id(root, &fs::symlink_metadata(root)?)?;
    let mut usage = DiskUsage {
        logical_bytes: 0,
        allocated_bytes: cfg!(unix).then_some(0),
        file_count: 0,
        skipped_links: 0,
        unreadable_entries: 0,
        complete: true,
        limit_reached: false,
    };
    let mut files = HashSet::new();
    let mut directories = HashSet::new();
    let mut pending = vec![root.to_path_buf()];
    let started = Instant::now();
    let mut scanned = 0;
    while let Some(path) = pending.pop() {
        if scanned >= ENTRY_LIMIT || started.elapsed() >= SCAN_LIMIT {
            usage.limit_reached = true;
            break;
        }
        let contents = (|| {
            literal_directory(&path)?;
            let metadata = fs::symlink_metadata(&path)?;
            let identity = file_id(&path, &metadata)?;
            if identity.0 != root_identity.0 {
                return Err(invalid("Workspace contains another filesystem."));
            }
            if identity.1 != 0 && !directories.insert(identity) {
                return Ok(None);
            }
            usage.count_blocks(&metadata);
            fs::read_dir(&path).map(Some)
        })();
        let entries = match contents {
            Ok(Some(entries)) => entries,
            Ok(None) => continue,
            Err(error) if path == root => return Err(error),
            Err(_) => {
                usage.unreadable_entries += 1;
                continue;
            }
        };
        for entry in entries {
            if scanned >= ENTRY_LIMIT || started.elapsed() >= SCAN_LIMIT {
                usage.limit_reached = true;
                break;
            }
            scanned += 1;
            if let Err(error) = entry
                .and_then(|entry| usage.visit(entry, root_identity.0, &mut files, &mut pending))
            {
                if error.kind() == io::ErrorKind::FileTooLarge {
                    return Err(error);
                }
                usage.unreadable_entries += 1;
            }
        }
    }
    if usage
        .allocated_bytes
        .is_some_and(|bytes| bytes > MAX_EXACT_BYTES)
    {
        return Err(invalid(
            "Workspace size exceeds the renderer's numeric range.",
        ));
    }
    literal_directory(root)?;
    if file_id(root, &fs::symlink_metadata(root)?)? != root_identity {
        return Err(invalid("The workspace was replaced during measurement."));
    }
    usage.complete = !usage.limit_reached && usage.unreadable_entries == 0;
    Ok(usage)
}

impl DiskUsage {
    /// Visits one lstat entry and uses only its metadata.
    fn visit(
        &mut self,
        entry: fs::DirEntry,
        root_device: u64,
        files: &mut HashSet<(u64, u64)>,
        pending: &mut Vec<PathBuf>,
    ) -> io::Result<()> {
        if entry.file_name().eq_ignore_ascii_case(".git") {
            return Ok(());
        }
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path)?;
        if is_link(&metadata) {
            self.skipped_links += 1;
        } else if metadata.is_dir() {
            pending.push(path);
        } else if metadata.is_file() {
            let identity = file_id(&path, &metadata)?;
            if identity.0 != root_device {
                return Err(invalid(
                    "Workspace contains a file from another filesystem.",
                ));
            }
            if identity.1 == 0 || files.insert(identity) {
                self.file_count += 1;
                self.logical_bytes = self.logical_bytes.saturating_add(metadata.len());
                if self.logical_bytes > MAX_EXACT_BYTES {
                    return Err(io::Error::new(
                        io::ErrorKind::FileTooLarge,
                        "Workspace size exceeds the renderer's numeric range.",
                    ));
                }
                self.count_blocks(&metadata);
            }
        }
        Ok(())
    }

    /// Uses filesystem-allocated blocks where the platform exposes them.
    fn count_blocks(&mut self, _metadata: &Metadata) {
        #[cfg(unix)]
        if let Some(total) = &mut self.allocated_bytes {
            use std::os::unix::fs::MetadataExt;
            *total = total.saturating_add(_metadata.blocks().saturating_mul(512));
        }
    }
}

/// Fingerprints the same sorted metadata tuples used by the compatibility backend.
pub fn change_fingerprint(root: &Path, inventory: &[&str]) -> io::Result<Option<String>> {
    if inventory.len() > ENTRY_LIMIT {
        return Err(invalid(
            "Workspace file inventory exceeds the supported size.",
        ));
    }
    literal_directory(root)?;
    let paths: BTreeSet<_> = inventory
        .iter()
        .map(|&path| (path.encode_utf16().collect::<Vec<_>>(), path))
        .collect();
    let original = file_id(root, &fs::symlink_metadata(root)?)?;
    let started = Instant::now();
    let mut hash = Sha256::new();
    for (_, relative) in paths {
        if started.elapsed() >= SCAN_LIMIT {
            return Ok(None);
        }
        let name = Path::new(relative);
        if name
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
            || relative.is_empty()
            || relative.contains('\0')
            || relative
                .split(['\\', '/'])
                .any(|name| matches!(name, ".." | ".git"))
        {
            return Err(invalid("Git returned an invalid source-relative path."));
        }
        let path = root.join(name);
        match measure_file(&path, root, original.0, relative, &mut hash) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                hash.update(json!([relative, "missing"]).to_string())
            }
            Err(_) => return Ok(None),
        }
    }
    literal_directory(root)?;
    let current = file_id(root, &fs::symlink_metadata(root)?)?;
    Ok((original == current).then(|| format!("{:x}", hash.finalize())))
}

/// Checks literal parents and hashes metadata or a link's text.
fn measure_file(
    path: &Path,
    root: &Path,
    device: u64,
    relative: &str,
    hash: &mut Sha256,
) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| invalid("Expected an inventory parent."))?;
    for directory in parent
        .ancestors()
        .take_while(|directory| *directory != root)
    {
        let metadata = fs::symlink_metadata(directory)?;
        if !metadata.is_dir() || is_link(&metadata) || file_id(directory, &metadata)?.0 != device {
            return Err(invalid(
                "Git file inventory contains a redirected directory.",
            ));
        }
    }
    let metadata = fs::symlink_metadata(path)?;
    if !(metadata.is_file() || is_link(&metadata)) || file_id(path, &metadata)?.0 != device {
        return Err(invalid("Git file inventory contains an unsupported entry."));
    }
    let (modified, changed, mode) = times_and_mode(path, &metadata)?;
    hash.update(
        json!([
            relative,
            metadata.len().to_string(),
            modified.to_string(),
            changed.to_string(),
            mode.to_string()
        ])
        .to_string(),
    );
    if is_link(&metadata) {
        let target = fs::read_link(path)?;
        hash.update(target.to_string_lossy().as_bytes());
    }
    Ok(())
}

/// Keeps nanosecond precision and Unix modes for the shared fingerprint format.
#[cfg(unix)]
fn times_and_mode(_: &Path, metadata: &Metadata) -> io::Result<(i128, i128, u32)> {
    use std::os::unix::fs::MetadataExt;
    Ok((
        i128::from(metadata.mtime()) * 1_000_000_000 + i128::from(metadata.mtime_nsec()),
        i128::from(metadata.ctime()) * 1_000_000_000 + i128::from(metadata.ctime_nsec()),
        metadata.mode(),
    ))
}

/// Gets metadata-change time from the Windows file attribute record used by Node.
#[cfg(windows)]
fn times_and_mode(path: &Path, metadata: &Metadata) -> io::Result<(i128, i128, u32)> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_BASIC_INFO, FileBasicInfo, GetFileInformationByHandleEx,
    };
    let file = crate::paths::open_attributes(path)?;
    let mut info = FILE_BASIC_INFO::default();
    // The open handle outlives the call and the destination has the layout requested.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileBasicInfo,
            (&mut info as *mut FILE_BASIC_INFO).cast(),
            size_of::<FILE_BASIC_INFO>() as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    let mode = if is_link(metadata) {
        0o120000
    } else {
        0o100000
    };
    let access = if metadata.permissions().readonly() {
        0o444
    } else {
        0o666
    };
    let nanos = |time| (i128::from(time) - 116_444_736_000_000_000) * 100;
    Ok((
        nanos(info.LastWriteTime),
        nanos(info.ChangeTime),
        mode | access,
    ))
}
