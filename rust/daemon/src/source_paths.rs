mod windows;

use std::io;
use std::path::Path;

use serde_json::Value;

use crate::application_wire::invalid;

/// Selects path rules independently of the daemon's host filesystem.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SourcePaths {
    Host,
    Posix,
    Custom,
}

impl SourcePaths {
    /// Picks the filesystem from the configured transport and its explicit local access setting.
    pub fn for_settings(kind: &str, settings: &Value) -> io::Result<Self> {
        match kind {
            "local" => Ok(Self::Host),
            "custom" if settings["hasLocalAccess"] == true => Ok(Self::Host),
            "custom" => Ok(Self::Custom),
            "wsl" | "ssh" => Ok(Self::Posix),
            _ => Err(invalid(
                "The Codex source has no native filesystem transport.",
            )),
        }
    }

    /// Applies transport path rules inside a transaction without granting local access on malformed JSON.
    pub fn for_saved(kind: &str, settings: &str) -> io::Result<Self> {
        Self::for_settings(kind, &serde_json::from_str(settings).unwrap_or(Value::Null))
    }

    /// Rejects relative paths and traversal without interpreting remote paths on the host.
    pub fn validate(self, path: &str) -> io::Result<()> {
        self.normalize(path).map(drop)
    }

    /// Normalizes a source-owned absolute path without resolving it in the daemon's filesystem.
    pub fn normalize(self, path: &str) -> io::Result<String> {
        match self {
            Self::Host => crate::native_git_worktrees::lexical_absolute(Path::new(path)),
            Self::Custom if windows::has_prefix(path) => windows::normalize(path),
            Self::Posix | Self::Custom => normalize_posix(path),
        }
    }

    /// Uses Windows conventions only for host Windows paths and absolute Windows custom paths.
    pub fn is_windows(self, path: &str) -> bool {
        match self {
            Self::Host => cfg!(windows),
            Self::Posix => false,
            Self::Custom => windows::has_prefix(path),
        }
    }

    /// Returns the parent in the source's namespace, keeping drive and share roots intact.
    pub fn parent(self, path: &str) -> io::Result<Option<String>> {
        let path = self.normalize(path)?;
        if self == Self::Host {
            return Path::new(&path)
                .parent()
                .map(crate::native_git_worktrees::lexical_absolute)
                .transpose();
        }
        let separator = if self.is_windows(&path) { '\\' } else { '/' };
        if path.ends_with(separator) {
            return Ok(None);
        }
        path.rfind(separator)
            .map(|index| self.normalize(&path[..=index]))
            .transpose()
    }

    /// Appends a known relative name using the source's own separators.
    pub fn join(self, parent: &str, relative: &str) -> String {
        if self.is_windows(parent) {
            let parent = parent.trim_end_matches(['\\', '/']);
            return format!("{parent}\\{}", relative.replace('/', "\\"));
        }
        join_posix(parent, relative)
    }

    /// Compares ancestry using the conventions of the source that owns the two paths.
    pub fn contains(self, root: &str, path: &str) -> io::Result<bool> {
        match self {
            Self::Host => Ok(crate::native_git_worktrees::same_path(root, path)
                || crate::native_git_worktrees::path_within(path, root)),
            Self::Custom if self.is_windows(root) && self.is_windows(path) => {
                let root = self.normalize(root)?.to_lowercase();
                let path = self.normalize(path)?.to_lowercase();
                Ok(root == path
                    || path
                        .strip_prefix(&root)
                        .is_some_and(|tail| root.ends_with('\\') || tail.starts_with('\\')))
            }
            Self::Custom if self.is_windows(root) || self.is_windows(path) => {
                self.validate(root)?;
                self.validate(path)?;
                Ok(false)
            }
            Self::Posix | Self::Custom => Ok(posix_contains(
                &normalize_posix(root)?,
                &normalize_posix(path)?,
            )),
        }
    }

    /// Compares the same directory spelling using its source's lexical path rules.
    pub fn same(self, left: &str, right: &str) -> io::Result<bool> {
        match self {
            Self::Host => {
                self.validate(left)?;
                self.validate(right)?;
                Ok(crate::native_git_worktrees::same_path(left, right))
            }
            Self::Custom if self.is_windows(left) && self.is_windows(right) => {
                Ok(self.normalize(left)?.to_lowercase() == self.normalize(right)?.to_lowercase())
            }
            Self::Posix | Self::Custom => Ok(self.normalize(left)? == self.normalize(right)?),
        }
    }

    /// Requires trust for this exact source directory and rejects conflicting literal aliases.
    pub fn trusted(self, projects: &Value, path: &str) -> bool {
        if self == Self::Host {
            return crate::native_git_worktrees::trusted(projects, path);
        }
        if self.validate(path).is_err() {
            return false;
        }
        let mut entries = projects
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(candidate, _)| self.same(candidate, path).is_ok_and(|same| same))
            .peekable();
        entries.peek().is_some() && entries.all(|(_, config)| config["trust_level"] == "trusted")
    }
}

/// Normalizes ordinary POSIX separators and dot components without following links or parent hops.
pub(crate) fn normalize_posix(path: &str) -> io::Result<String> {
    if !path.starts_with('/') || path.starts_with("//") || path.contains('\0') {
        return Err(invalid(
            "Choose an absolute POSIX path on the Codex source.",
        ));
    }
    let mut result = String::new();
    for component in path.split('/').filter(|part| !matches!(*part, "" | ".")) {
        if component == ".." {
            return Err(invalid(
                "A source path cannot contain a parent directory component.",
            ));
        }
        result.push('/');
        result.push_str(component);
    }
    if result.is_empty() {
        result.push('/');
    }
    Ok(result)
}

/// Appends a known relative name inside a POSIX directory without using host path separators.
pub(crate) fn join_posix(parent: &str, name: &str) -> String {
    format!("{}/{}", parent.trim_end_matches('/'), name)
}

/// Tests exact case-sensitive POSIX ancestry after the caller validates both paths.
pub(crate) fn posix_contains(root: &str, path: &str) -> bool {
    root == "/"
        || root == path
        || path
            .strip_prefix(root)
            .is_some_and(|tail| tail.starts_with('/'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_posix_path_should_keep_case_and_boundaries_on_every_host() {
        assert_eq!(
            normalize_posix("/srv/Repo//./src/").unwrap(),
            "/srv/Repo/src"
        );
        assert_eq!(
            normalize_posix("/srv/name\\literal").unwrap(),
            "/srv/name\\literal"
        );
        let paths = SourcePaths::Posix;
        assert!(paths.contains("/srv/Repo", "/srv/Repo/src").unwrap());
        assert!(!paths.contains("/srv/Repo", "/srv/Repo2").unwrap());
        assert!(!paths.contains("/srv/Repo", "/srv/repo/src").unwrap());
        for (path, message) in [
            ("C:\\work", "absolute POSIX path"),
            ("//host/share", "absolute POSIX path"),
            ("/srv/../work", "parent directory component"),
            ("relative", "absolute POSIX path"),
        ] {
            let error = paths.validate(path).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert!(error.to_string().contains(message));
        }
    }

    #[test]
    fn test_custom_paths_should_preserve_windows_roots_and_keep_posix_case_sensitive() {
        let paths =
            SourcePaths::for_settings("custom", &serde_json::json!({"hasLocalAccess":false}))
                .unwrap();
        assert_eq!(
            paths.normalize(r"Z:/Projects/./Client/").unwrap(),
            r"Z:\Projects\Client"
        );
        assert_eq!(
            paths.parent(r"Z:\Projects").unwrap().as_deref(),
            Some("Z:\\")
        );
        assert_eq!(
            paths
                .parent(r"\\Fixture\Shared\Project")
                .unwrap()
                .as_deref(),
            Some("\\\\Fixture\\Shared\\")
        );
        assert_eq!(paths.parent(r"\\Fixture\Shared").unwrap(), None);
        assert!(
            paths
                .same(r"\\Fixture\Shared\Project", "//fixture/shared/PROJECT")
                .unwrap()
        );
        assert!(
            paths
                .contains(r"Z:\Projects", r"z:\projects\Client")
                .unwrap()
        );
        assert!(
            !paths
                .contains(r"Z:\Projects", r"z:\projects-old\Client")
                .unwrap()
        );
        assert!(!paths.contains("/Projects", r"z:\Projects").unwrap());
        assert!(!paths.same("/Projects", "/projects").unwrap());
        for path in [
            r"Z:Project",
            r"\Project",
            r"Z:\..\Project",
            r"Z:\Project:stream",
            r"\\?\Z:\Project",
            r"\\share",
        ] {
            assert_eq!(
                paths.validate(path).unwrap_err().kind(),
                io::ErrorKind::InvalidData,
                "{path}"
            );
        }
        assert!(paths.trusted(
            &serde_json::json!({r"Z:\PROJECTS":{"trust_level":"trusted"}}),
            "z:/projects",
        ));
    }
}
