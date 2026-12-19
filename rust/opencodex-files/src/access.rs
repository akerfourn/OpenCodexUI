use std::fs::{self, Metadata};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::paths::{is_link, lexical_absolute, same_path};

use super::{Failure, FileResult, platform};

/// The workspace's saved authorization for one external link destination.
#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Access {
    Denied,
    ReadOnly,
    ReadWrite,
}

/// A grant supplied by the backend after checking the project and source scope.
#[derive(Deserialize, Serialize)]
pub struct Grant {
    pub destination: String,
    pub access: Access,
}

/// The confirmed canonical destination and its effective access.
#[derive(Deserialize, Serialize)]
pub struct LinkAccess {
    pub destination: String,
    pub access: Access,
    pub external: bool,
}

pub(super) struct Resolved {
    pub path: PathBuf,
    pub read_only: bool,
    pub link: Option<LinkAccess>,
    pub metadata: Metadata,
}

/// A canonical workspace and its grants, already filtered by the application.
pub(super) struct Tree {
    pub root: PathBuf,
    requested_root: PathBuf,
    root_identity: platform::Identity,
    grants: Vec<Grant>,
}

impl Tree {
    /// Resolves the selected workspace root once, including supported root aliases.
    pub fn new(path: &Path, grants: Vec<Grant>) -> FileResult<Self> {
        lexical_absolute(path)?;
        let root = path.canonicalize()?;
        let handle = platform::open_directory(&root)?;
        let root_identity = platform::identity(&handle, &handle.metadata()?)?;
        Ok(Self {
            root,
            requested_root: path.into(),
            root_identity,
            grants,
        })
    }

    /// Checks that a saved root alias has not changed since opening this operation.
    pub fn verify_root(&self) -> FileResult<()> {
        let current = self.requested_root.canonicalize()?;
        let handle = platform::open_directory(&current)?;
        if !equal(&self.root, &current)
            || platform::identity(&handle, &handle.metadata()?)? != self.root_identity
        {
            return Err(Failure::new(
                "conflict",
                "The workspace directory changed during the operation.",
            ));
        }
        Ok(())
    }

    /// Resolves links one component at a time and inherits the most restrictive grant.
    pub fn resolve(&self, relative: &str, inspect_link: bool) -> FileResult<Resolved> {
        let names = components(relative)?;
        let mut path = self.root.clone();
        let mut ancestors = vec![path.clone()];
        let mut read_only = false;
        let mut link = None;
        for (index, name) in names.iter().enumerate() {
            let next = path.join(name);
            let metadata = fs::symlink_metadata(&next)?;
            path = next.canonicalize()?;
            if ancestors.iter().any(|ancestor| equal(ancestor, &path)) {
                return Err(Failure::new(
                    "symlink",
                    "Symbolic link points to an ancestor directory.",
                ));
            }
            ancestors.push(path.clone());
            if is_link(&metadata) {
                let inspected = self.inspect_destination(&path, read_only)?;
                if inspected.access == Access::Denied && !(inspect_link && index + 1 == names.len())
                {
                    return Err(Failure::new(
                        "accessDenied",
                        "Access to this external symbolic link has not been authorized.",
                    ));
                }
                read_only |= inspected.access != Access::ReadWrite;
                link = Some(inspected);
            } else {
                if !equal(&next, &path) {
                    return Err(Failure::new(
                        "conflict",
                        "A directory or file changed while resolving its path.",
                    ));
                }
                link = None;
            }
        }
        let metadata = fs::symlink_metadata(&path)?;
        if is_link(&metadata) {
            return Err(Failure::new(
                "conflict",
                "The resolved entry was replaced by a link.",
            ));
        }
        Ok(Resolved {
            path,
            read_only,
            link,
            metadata,
        })
    }

    /// Reads only the authorization metadata of the selected final link.
    pub fn link_access(&self, relative: &str) -> FileResult<LinkAccess> {
        self.resolve(relative, true)?.link.ok_or_else(|| {
            Failure::new(
                "invalidPath",
                "The selected entry is no longer a symbolic link.",
            )
        })
    }

    /// Determines the exact grant for a canonical external destination.
    fn inspect_destination(&self, path: &Path, read_only: bool) -> FileResult<LinkAccess> {
        let destination = lexical_absolute(path)?;
        let external = !contains(&self.root, path);
        let mut access = if external {
            self.grants
                .iter()
                .find(|grant| grant.destination == destination)
                .map_or(Access::Denied, |grant| grant.access)
        } else {
            Access::ReadWrite
        };
        if read_only && access == Access::ReadWrite {
            access = Access::ReadOnly;
        }
        Ok(LinkAccess {
            destination,
            external,
            access,
        })
    }

    /// Lists only direct entries and keeps inaccessible links visible with their error codes.
    pub fn list(&self, relative: &str) -> FileResult<Value> {
        let directory = self.resolve(relative, false)?;
        let handle = platform::open_directory(&directory.path)?;
        let starting = platform::identity(&handle, &handle.metadata()?)?;
        let mut entries = Vec::new();
        for item in fs::read_dir(&directory.path)? {
            if entries.len() == 10_000 {
                return Err(Failure::new(
                    "tooLarge",
                    "Directory contains more than 10,000 entries.",
                ));
            }
            let item = item?;
            let name = item
                .file_name()
                .into_string()
                .map_err(|_| Failure::new("encoding", "Directory entry name is not UTF-8."))?;
            let metadata = fs::symlink_metadata(item.path())?;
            let mut entry = json!({"name":name,"kind":entry_kind(&metadata)});
            if is_link(&metadata) {
                self.describe_link(&mut entry, relative, &name, &item.path());
            }
            entries.push(entry);
        }
        let latest = self.resolve(relative, false)?;
        let observed = platform::open_directory(&latest.path)?;
        if !equal(&latest.path, &directory.path)
            || platform::identity(&observed, &observed.metadata()?)? != starting
        {
            return Err(Failure::new(
                "conflict",
                "The directory changed during listing.",
            ));
        }
        entries.sort_by(|left, right| {
            let directory_order =
                (right["kind"] == "directory").cmp(&(left["kind"] == "directory"));
            directory_order.then_with(|| {
                left["name"]
                    .as_str()
                    .unwrap_or_default()
                    .encode_utf16()
                    .cmp(right["name"].as_str().unwrap_or_default().encode_utf16())
            })
        });
        Ok(Value::Array(entries))
    }

    /// Labels a link while inspecting only its target kind and permissions.
    fn describe_link(&self, entry: &mut Value, parent: &str, name: &str, path: &Path) {
        let description = (|| {
            let raw = fs::read_link(path)?;
            let shown =
                lexical_absolute(&raw).unwrap_or_else(|_| raw.to_string_lossy().into_owned());
            entry["linkTarget"] = json!(shown);
            let relative = [parent, name]
                .into_iter()
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join("/");
            let resolved = self.resolve(&relative, true)?;
            let link = resolved.link.ok_or_else(|| {
                Failure::new("conflict", "The symbolic link changed during listing.")
            })?;
            if link.access == Access::Denied {
                entry["linkError"] = json!("accessDenied");
            }
            entry["kind"] = json!(entry_kind(&resolved.metadata));
            entry["linkAccess"] = json!(link);
            Ok::<_, Failure>(())
        })();
        if let Err(error) = description {
            entry["linkError"] = json!(if error.code == "notFound" {
                "inaccessible"
            } else {
                &error.code
            });
        }
    }
}

/// Validates renderer paths using the same portable relative syntax on every host.
pub(super) fn components(relative: &str) -> FileResult<Vec<&str>> {
    if relative.starts_with('/')
        || relative.contains(['\\', ':', '\0'])
        || relative.split('/').any(|part| matches!(part, "." | ".."))
    {
        return Err(Failure::new(
            "invalidPath",
            "Expected a workspace-relative path.",
        ));
    }
    Ok(relative
        .split('/')
        .filter(|part| !part.is_empty())
        .collect())
}

/// Compares canonical source paths, ignoring the Win32 namespace spelling.
pub(super) fn equal(left: &Path, right: &Path) -> bool {
    match (lexical_absolute(left), lexical_absolute(right)) {
        (Ok(left), Ok(right)) => same_path(&left, &right),
        _ => left == right,
    }
}

/// Tests ancestry using components, so similarly named siblings stay distinct.
pub(super) fn contains(root: &Path, path: &Path) -> bool {
    path.ancestors().any(|ancestor| ancestor == root)
}

/// Returns the existing explorer kind without following an unresolved link.
pub(super) fn entry_kind(metadata: &Metadata) -> &'static str {
    if is_link(metadata) {
        "symlink"
    } else if metadata.is_dir() {
        "directory"
    } else if metadata.is_file() {
        "file"
    } else {
        "other"
    }
}
