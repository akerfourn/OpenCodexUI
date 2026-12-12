use std::collections::{BTreeSet, HashSet};
use std::fs::{self, Metadata};
use std::io;
use std::path::{Component, Path};
use std::time::{Duration, Instant};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::actions::available;
use crate::application_wire::invalid;
use crate::native_directory::file_id;
use crate::native_git_worktrees::{git, is_checkout_root, is_link, literal_directory};
use crate::native_runtime::{Context, required};
use crate::native_worktrees::require_local;

const ENTRY_LIMIT: usize = 100_000;
const SCAN_LIMIT: Duration = Duration::from_secs(20);

/// Measures one verified checkout without following links, mount points or Git metadata.
pub(super) fn disk(context: &Context, db: &Connection, input: &Value) -> io::Result<Value> {
    let path = target(context, db, input)?;
    let root = Path::new(path);
    literal_directory(root)?;
    let measurement = measure(root)?;
    target(context, db, input)?;
    let measured_at = now(db)?;
    Ok(
        json!({"projectId":input["projectId"],"workspaceId":input["workspaceId"],"sourceId":input["sourceId"],
        "workspacePath":path,"measuredAt":measured_at,"logicalBytes":measurement.logical,
        "allocatedBytes":measurement.allocated,"fileCount":measurement.file_count,"skippedLinks":measurement.links,
        "unreadableEntries":measurement.unreadable,"complete":!measurement.limited && measurement.unreadable == 0,
        "limitReached":measurement.limited}),
    )
}

struct Measurement {
    logical: u64,
    allocated: Option<u64>,
    file_count: usize,
    files: HashSet<(u64, u64)>,
    links: usize,
    unreadable: usize,
    limited: bool,
}

/// Bounds the scan and counts each physical file only once, including hard links.
fn measure(root: &Path) -> io::Result<Measurement> {
    let root_device = file_id(root, &fs::symlink_metadata(root)?)?.0;
    let mut result = Measurement {
        logical: 0,
        allocated: cfg!(unix).then_some(0),
        file_count: 0,
        files: HashSet::new(),
        links: 0,
        unreadable: 0,
        limited: false,
    };
    let mut directories = HashSet::new();
    let mut pending = vec![root.to_path_buf()];
    let started = Instant::now();
    let mut scanned = 0;
    while let Some(path) = pending.pop() {
        if scanned >= ENTRY_LIMIT || started.elapsed() >= SCAN_LIMIT {
            result.limited = true;
            break;
        }
        let contents = (|| {
            literal_directory(&path)?;
            let metadata = fs::symlink_metadata(&path)?;
            let id = file_id(&path, &metadata)?;
            if id.0 != root_device {
                return Err(invalid("Workspace contains another filesystem."));
            }
            if id.1 != 0 && !directories.insert(id) {
                return Ok(None);
            }
            result.count_blocks(&metadata);
            fs::read_dir(&path).map(Some)
        })();
        let entries = match contents {
            Ok(Some(entries)) => entries,
            Ok(None) => continue,
            Err(error) if path == root => return Err(error),
            Err(_) => {
                result.unreadable += 1;
                continue;
            }
        };
        for entry in entries {
            if scanned >= ENTRY_LIMIT || started.elapsed() >= SCAN_LIMIT {
                result.limited = true;
                break;
            }
            scanned += 1;
            if let Err(error) =
                entry.and_then(|entry| result.visit(entry, root_device, &mut pending))
            {
                if error.kind() == io::ErrorKind::FileTooLarge {
                    return Err(error);
                }
                result.unreadable += 1;
            }
        }
    }
    if result
        .allocated
        .is_some_and(|bytes| bytes > 9_007_199_254_740_991)
    {
        return Err(invalid(
            "Workspace size exceeds the renderer's numeric range.",
        ));
    }
    Ok(result)
}

impl Measurement {
    /// Visits one lstat entry and never reads file data.
    fn visit(
        &mut self,
        entry: fs::DirEntry,
        root_device: u64,
        pending: &mut Vec<std::path::PathBuf>,
    ) -> io::Result<()> {
        if entry.file_name().eq_ignore_ascii_case(".git") {
            return Ok(());
        }
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path)?;
        if is_link(&metadata) {
            self.links += 1;
        } else if metadata.is_dir() {
            pending.push(path);
        } else if metadata.is_file() {
            let id = file_id(&path, &metadata)?;
            if id.0 != root_device {
                return Err(invalid(
                    "Workspace contains a file from another filesystem.",
                ));
            }
            if id.1 == 0 || self.files.insert(id) {
                self.file_count += 1;
                self.logical = self.logical.saturating_add(metadata.len());
                if self.logical > 9_007_199_254_740_991 {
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
        if let Some(total) = &mut self.allocated {
            use std::os::unix::fs::MetadataExt;
            *total = total.saturating_add(_metadata.blocks().saturating_mul(512));
        }
    }
}

/// Stores a complete observation using the existing activity baseline, guarded by source and path.
pub(super) fn changes(context: &Context, db: &mut Connection, input: &Value) -> io::Result<Value> {
    let path = target(context, db, input)?;
    literal_directory(Path::new(path))?;
    if !is_checkout_root(path)? {
        return Err(invalid(
            "Change checks require the exact root of a Git checkout.",
        ));
    }
    let status = git_status(path)?;
    let paths = checked_inventory(
        path,
        &[
            "ls-files",
            "--cached",
            "--others",
            "--exclude-standard",
            "-z",
        ],
    )?;
    let metadata = metadata_hash(Path::new(path), &paths)?;
    let stable = status == git_status(path)?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(io::Error::other)?;
    target(context, &tx, input)?;
    let time = now(&tx)?;
    let has_changes = status
        .split_terminator('\0')
        .any(|line| !line.is_empty() && !line.starts_with("# "));
    let id = required(input, "workspaceId")?;
    let previous = tx
        .query_row(
            "SELECT checked_at,last_changed_at,fingerprint,workspace_path
        FROM workspace_change_observations WHERE workspace_id=? AND project_id=? AND source_id=?",
            params![
                id,
                required(input, "projectId")?,
                required(input, "sourceId")?
            ],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            },
        )
        .optional()
        .map_err(io::Error::other)?;
    let mut last_changed = previous.as_ref().and_then(|(_, date, _, _)| date.clone());
    let state = match metadata.filter(|_| stable) {
        Some(metadata) => {
            let mut hash = Sha256::new();
            hash.update(status.as_bytes());
            hash.update(metadata.as_bytes());
            let fingerprint = format!("{:x}", hash.finalize());
            if let Some((checked, _, old, old_path)) = &previous {
                if checked > &time {
                    return Err(invalid("Workspace observation clock moved backwards."));
                }
                if old_path == path && old != &fingerprint {
                    last_changed = Some(time.clone());
                }
            }
            tx.execute("INSERT INTO workspace_change_observations
                (workspace_id,project_id,source_id,workspace_path,fingerprint,checked_at,last_changed_at,has_changes)
                VALUES(?,?,?,?,?,?,?,?) ON CONFLICT(workspace_id) DO UPDATE SET project_id=excluded.project_id,
                source_id=excluded.source_id,workspace_path=excluded.workspace_path,fingerprint=excluded.fingerprint,
                checked_at=excluded.checked_at,last_changed_at=excluded.last_changed_at,has_changes=excluded.has_changes",
                params![id,required(input,"projectId")?,required(input,"sourceId")?,path,fingerprint,time,last_changed,has_changes])
                .map_err(io::Error::other)?;
            "checked"
        }
        None => "partial",
    };
    tx.commit().map_err(io::Error::other)?;
    Ok(
        json!({"projectId":input["projectId"],"workspaceId":id,"sourceId":input["sourceId"],"workspacePath":path,
        "checkedAt":time,"lastChangedAt":last_changed,"hasChanges":has_changes,"state":state}),
    )
}

/// Checks the workspace's actual source and exact requested path around a scan.
fn target<'a>(context: &Context, db: &Connection, input: &'a Value) -> io::Result<&'a str> {
    require_local(context, required(input, "sourceId")?)?;
    let path = required(input, "workspacePath")?;
    if available(db, input)?["path"] != path {
        return Err(invalid(
            "Workspace context changed. Refresh before checking it.",
        ));
    }
    Ok(path)
}

/// Reads Git status while ignoring counters that change when fetching a remote.
fn git_status(path: &str) -> io::Result<String> {
    let status = checked_inventory(
        path,
        &[
            "status",
            "--porcelain=v2",
            "--branch",
            "-z",
            "--untracked-files=all",
            "--no-ahead-behind",
        ],
    )?;
    Ok(status
        .split('\0')
        .filter(|line| !line.starts_with("# branch.upstream ") && !line.starts_with("# branch.ab "))
        .collect::<Vec<_>>()
        .join("\0"))
}

/// Accepts only complete inventories within the same cap as the desktop.
fn checked_inventory(path: &str, args: &[&str]) -> io::Result<String> {
    let output = git(path, args)?;
    if output.len() > 2 * 1024 * 1024 || (!output.is_empty() && !output.ends_with('\0')) {
        return Err(invalid("Git change inventory is incomplete."));
    }
    Ok(output)
}

/// Fingerprints the same sorted metadata tuples used by the compatibility backend.
fn metadata_hash(root: &Path, inventory: &str) -> io::Result<Option<String>> {
    let paths: BTreeSet<_> = inventory
        .split_terminator('\0')
        .map(|path| (path.encode_utf16().collect::<Vec<_>>(), path))
        .collect();
    if paths.len() > ENTRY_LIMIT {
        return Err(invalid(
            "Workspace file inventory exceeds the supported size.",
        ));
    }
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
    let current = file_id(root, &fs::symlink_metadata(root)?)?;
    Ok((original == current).then(|| format!("{:x}", hash.finalize())))
}

/// Checks literal parents and hashes metadata or a link's text without reading user files.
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

/// Gets metadata-change time from the same Windows file attribute record as Node.
#[cfg(windows)]
fn times_and_mode(path: &Path, metadata: &Metadata) -> io::Result<(i128, i128, u32)> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_BASIC_INFO, FileBasicInfo, GetFileInformationByHandleEx,
    };
    let file = crate::native_directory::open_attributes(path)?;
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

/// Uses the persisted profile's timestamp format for completed observations.
fn now(db: &Connection) -> io::Result<String> {
    db.query_row("SELECT strftime('%Y-%m-%dT%H:%M:%fZ','now')", [], |row| {
        row.get(0)
    })
    .map_err(io::Error::other)
}
