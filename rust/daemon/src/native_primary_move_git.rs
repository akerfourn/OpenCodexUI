use std::io;

use opencodex_files::directories::{Directory, Marker};
use serde::{Deserialize, Serialize};

use super::PrincipalMove;
use super::source::{MoveSource, moved_path, overlaps};
use crate::application_wire::invalid;
use crate::native_git_worktrees::{self, Checkout, parse_inventory};
use crate::source_paths::SourcePaths;

#[derive(Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Registry {
    pub common_directory: String,
    pub checkouts: Vec<FrozenCheckout>,
}

#[derive(Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct FrozenCheckout {
    pub path: String,
    pub destination_path: String,
    pub bare: bool,
    identity: String,
    git_directory: String,
    git_identity: String,
    marker_hash: Option<String>,
    head: Option<String>,
    branch: Option<String>,
}

impl Registry {
    /// Validates membership during preparation against the actual Git registry.
    pub fn contains(&self, paths: SourcePaths, path: &str) -> bool {
        self.checkouts
            .iter()
            .any(|entry| !entry.bare && same(paths, &entry.path, path))
    }
}

/// Freezes all registered checkout links, including checkouts outside the directory being moved.
pub(super) fn capture(
    files: &MoveSource<'_, '_>,
    from: &str,
    to: &str,
    root: &Directory,
) -> io::Result<Option<Registry>> {
    if root.looks_bare {
        return Err(invalid("Bare repositories require a manual move."));
    }
    if root.marker == Marker::Missing {
        return Ok(None);
    }
    let paths = files.client.paths;
    let git = files.git();
    let common = git.repository(from)?;
    if overlaps(paths, &common, to)? {
        return Err(invalid(
            "The destination overlaps Git's administrative directory.",
        ));
    }
    let mut checkouts = Vec::new();
    for entry in git.inventory(from)? {
        if (entry.unavailable && !entry.bare) || entry.locked_reason.is_some() {
            return Err(invalid(
                "All Git worktrees must be available and unlocked before moving the project.",
            ));
        }
        if overlaps(paths, to, &entry.path)? {
            return Err(invalid(
                "The destination overlaps a registered Git checkout.",
            ));
        }
        checkouts.push(capture_checkout(files, entry, from, to, &common)?);
    }
    let registry = Registry {
        common_directory: common,
        checkouts,
    };
    if !registry.contains(paths, from) {
        return Err(invalid(
            "The principal directory must be a registered checkout root.",
        ));
    }
    Ok(Some(registry))
}

/// Rejects unsupported linked repositories and pins each checkout to an administrative identity.
fn capture_checkout(
    files: &MoveSource<'_, '_>,
    entry: Checkout,
    from: &str,
    to: &str,
    common: &str,
) -> io::Result<FrozenCheckout> {
    let paths = files.client.paths;
    let directory = files.inspect(&entry.path)?;
    let admin = if entry.bare {
        common.into()
    } else {
        administrative_path(files, &entry.path)?
    };
    if !entry.bare {
        require_link(files, &entry.path, &admin, common)?;
        if (directory.marker == Marker::Directory) != paths.same(&admin, common)?
            || directory.marker == Marker::Missing
        {
            return Err(invalid(
                "Separate or unsupported Git administrative directories require a manual move.",
            ));
        }
        if !files
            .git()
            .git(&entry.path, &["submodule", "status", "--recursive"])?
            .trim()
            .is_empty()
        {
            return Err(invalid(
                "Repositories with submodules require a manual move.",
            ));
        }
    }
    Ok(FrozenCheckout {
        destination_path: moved_path(paths, &entry.path, from, to)?,
        identity: directory.identity,
        git_identity: files.identity(&admin)?,
        git_directory: admin,
        marker_hash: directory.marker_hash,
        head: (!entry.head.is_empty()).then_some(entry.head),
        branch: entry.branch,
        bare: entry.bare,
        path: entry.path,
    })
}

/// Repairs a known registry and then verifies every checkout in its final location.
pub(super) fn repair(
    files: &MoveSource<'_, '_>,
    movement: &PrincipalMove,
    after: &Directory,
) -> io::Result<()> {
    let Some(registry) = &movement.snapshot.git else {
        if after.marker != Marker::Missing || after.looks_bare {
            return Err(invalid("Project Git topology changed during movement."));
        }
        return Ok(());
    };
    let paths = files.client.paths;
    let git = files.git();
    let common = moved_path(
        paths,
        &registry.common_directory,
        &movement.from,
        &movement.to,
    )?;
    let before = git.git(
        &movement.to,
        &[
            "--git-dir",
            &common,
            "worktree",
            "list",
            "--porcelain",
            "-z",
        ],
    )?;
    verify_registry(paths, registry, &parse_inventory(&before, paths)?, false)?;
    let mut args = vec!["--git-dir", common.as_str(), "worktree", "repair", "--"];
    for frozen in &registry.checkouts {
        let path = &frozen.destination_path;
        let expected = moved_path(paths, &frozen.path, &movement.from, &movement.to)?;
        if !paths.same(path, &expected)? {
            return Err(invalid(
                "Git checkout destination changed in the move journal.",
            ));
        }
        let observed = files.inspect(path)?;
        let admin = moved_path(paths, &frozen.git_directory, &movement.from, &movement.to)?;
        if observed.identity != frozen.identity || files.identity(&admin)? != frozen.git_identity {
            return Err(invalid(
                "A Git checkout or administrative directory was replaced. Review its links before recovery.",
            ));
        }
        if !frozen.bare {
            if observed.marker_hash != frozen.marker_hash {
                require_link(files, path, &admin, &common)?;
            }
            args.push(path);
        }
    }
    git.git(&movement.to, &args)?;
    verify_registry(paths, registry, &git.inventory(&movement.to)?, true)?;
    for checkout in registry.checkouts.iter().filter(|checkout| !checkout.bare) {
        let admin = moved_path(paths, &checkout.git_directory, &movement.from, &movement.to)?;
        require_link(files, &checkout.destination_path, &admin, &common)?;
    }
    Ok(())
}

/// Checks a complete one-to-one inventory and allows stale path records only before Git repair.
fn verify_registry(
    paths: SourcePaths,
    frozen: &Registry,
    observed: &[Checkout],
    repaired: bool,
) -> io::Result<()> {
    if observed.len() != frozen.checkouts.len() {
        return Err(invalid("Git worktree registry changed during movement."));
    }
    for expected in &frozen.checkouts {
        let matches = observed
            .iter()
            .filter(|entry| {
                (same(paths, &entry.path, &expected.destination_path)
                    || (!repaired && same(paths, &entry.path, &expected.path)))
                    && expected.head.as_deref()
                        == (!entry.head.is_empty()).then_some(entry.head.as_str())
                    && expected.branch == entry.branch
                    && expected.bare == entry.bare
                    && entry.locked_reason.is_none()
                    && (!repaired || !entry.unavailable || entry.bare)
            })
            .count();
        if matches != 1 {
            return Err(invalid(
                "Git worktree registry contains an unverified checkout.",
            ));
        }
    }
    Ok(())
}

/// Rechecks the checkout root and both administrative boundaries through Git.
fn require_link(
    files: &MoveSource<'_, '_>,
    path: &str,
    admin: &str,
    common: &str,
) -> io::Result<()> {
    let paths = files.client.paths;
    let git = files.git();
    let root_matches = match paths {
        SourcePaths::Host => native_git_worktrees::is_checkout_root(path)?,
        SourcePaths::Posix | SourcePaths::Custom => {
            paths.same(&remote_directory(files, path, "--show-toplevel")?, path)?
        }
    };
    if !root_matches
        || !paths.same(&administrative_path(files, path)?, admin)?
        || !paths.same(&git.repository(path)?, common)?
    {
        return Err(invalid("Git checkout links could not be verified."));
    }
    Ok(())
}

/// Resolves main or linked Git administrative paths in their own filesystem.
fn administrative_path(files: &MoveSource<'_, '_>, path: &str) -> io::Result<String> {
    match files.client.paths {
        SourcePaths::Host => native_git_worktrees::administrative_path(path),
        SourcePaths::Posix | SourcePaths::Custom => {
            remote_directory(files, path, "--absolute-git-dir")
        }
    }
}

/// Reads one complete source-native path from Git.
fn remote_directory(files: &MoveSource<'_, '_>, path: &str, flag: &str) -> io::Result<String> {
    let output = files.git().git(path, &["rev-parse", flag])?;
    let path = output
        .strip_suffix('\n')
        .ok_or_else(|| invalid("Git directory reply is incomplete."))?;
    files
        .client
        .paths
        .normalize(path.strip_suffix('\r').unwrap_or(path))
}

/// Treats invalid paths as a failed match in a previously verified registry.
fn same(paths: SourcePaths, left: &str, right: &str) -> bool {
    paths.same(left, right).unwrap_or(false)
}
