use std::io;
use std::path::Path;

use serde_json::Value;

use crate::application_wire::invalid;

/// Separates paths in the daemon's filesystem from paths owned by a POSIX source.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SourcePaths {
    Host,
    Posix,
}

impl SourcePaths {
    /// Picks the filesystem from the configured transport and its explicit local access setting.
    pub fn for_settings(kind: &str, settings: &Value) -> io::Result<Self> {
        match kind {
            "local" => Ok(Self::Host),
            "custom" if settings["hasLocalAccess"] == true => Ok(Self::Host),
            "custom" | "wsl" | "ssh" => Ok(Self::Posix),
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
        match self {
            Self::Host => crate::native_git_worktrees::lexical_absolute(Path::new(path)).map(drop),
            Self::Posix => normalize_posix(path).map(drop),
        }
    }

    /// Compares ancestry using the conventions of the source that owns the two paths.
    pub fn contains(self, root: &str, path: &str) -> io::Result<bool> {
        match self {
            Self::Host => Ok(crate::native_git_worktrees::same_path(root, path)
                || crate::native_git_worktrees::path_within(path, root)),
            Self::Posix => Ok(posix_contains(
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
            Self::Posix => Ok(normalize_posix(left)? == normalize_posix(right)?),
        }
    }

    /// Requires trust for this exact source directory and rejects conflicting literal aliases.
    pub fn trusted(self, projects: &Value, path: &str) -> bool {
        if self == Self::Host {
            return crate::native_git_worktrees::trusted(projects, path);
        }
        let Ok(path) = normalize_posix(path) else {
            return false;
        };
        let mut entries = projects
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(candidate, _)| {
                normalize_posix(candidate).is_ok_and(|candidate| candidate == path)
            })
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
}
