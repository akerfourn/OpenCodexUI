use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::{PrincipalMove, moved_path, overlaps};
use crate::application_wire::invalid;
use crate::native_directory::{self, Directory, Marker};
use crate::native_git_worktrees::{
    Checkout, administrative_path, git, inventory, inventory_at, is_checkout_root, repository,
    same_path,
};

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
    pub fn contains(&self, path: &str) -> bool {
        self.checkouts
            .iter()
            .any(|entry| !entry.bare && same_path(&entry.path, path))
    }
}

/// Freezes all registered checkout links, including checkouts outside the directory being moved.
pub(super) fn capture(from: &str, to: &str) -> io::Result<Option<Registry>> {
    let root = native_directory::inspect(Path::new(from))?;
    if root.looks_bare {
        return Err(invalid("Bare repositories require a manual move."));
    }
    if root.marker == Marker::Missing {
        return Ok(None);
    }
    let common = repository(from)?;
    if overlaps(&common, to) {
        return Err(invalid(
            "The destination overlaps Git's administrative directory.",
        ));
    }
    let mut checkouts = Vec::new();
    for entry in inventory(from)? {
        if (entry.unavailable && !entry.bare) || entry.locked_reason.is_some() {
            return Err(invalid(
                "All Git worktrees must be available and unlocked before moving the project.",
            ));
        }
        if overlaps(to, &entry.path) {
            return Err(invalid(
                "The destination overlaps a registered Git checkout.",
            ));
        }
        checkouts.push(capture_checkout(entry, from, to, &common)?);
    }
    let registry = Registry {
        common_directory: common,
        checkouts,
    };
    if !registry.contains(from) {
        return Err(invalid(
            "The principal directory must be a registered checkout root.",
        ));
    }
    Ok(Some(registry))
}

/// Rejects unsupported linked repositories and pins each checkout to an administrative identity.
fn capture_checkout(
    entry: Checkout,
    from: &str,
    to: &str,
    common: &str,
) -> io::Result<FrozenCheckout> {
    let directory = native_directory::inspect(Path::new(&entry.path))?;
    let admin = if entry.bare {
        common.into()
    } else {
        administrative_path(&entry.path)?
    };
    if !entry.bare {
        require_link(&entry.path, &admin, common)?;
        if (directory.marker == Marker::Directory) != same_path(&admin, common)
            || directory.marker == Marker::Missing
        {
            return Err(invalid(
                "Separate or unsupported Git administrative directories require a manual move.",
            ));
        }
        let files = git(&entry.path, &["ls-files", "--stage", "-z"])?;
        if files
            .split_terminator('\0')
            .any(|entry| entry.starts_with("160000 "))
        {
            return Err(invalid(
                "Repositories with submodules require a manual move.",
            ));
        }
    }
    Ok(FrozenCheckout {
        destination_path: moved_path(&entry.path, from, to)?,
        identity: directory.identity,
        git_identity: native_directory::identity(Path::new(&admin))?,
        git_directory: admin,
        marker_hash: directory.marker_hash,
        head: (!entry.head.is_empty()).then_some(entry.head),
        branch: entry.branch,
        bare: entry.bare,
        path: entry.path,
    })
}

/// Repairs a known registry and then verifies every checkout in its final location.
pub(super) fn repair(movement: &PrincipalMove, after: &Directory) -> io::Result<()> {
    let Some(registry) = &movement.snapshot.git else {
        if after.marker != Marker::Missing || after.looks_bare {
            return Err(invalid("Project Git topology changed during movement."));
        }
        return Ok(());
    };
    let common = moved_path(&registry.common_directory, &movement.from, &movement.to)?;
    let before = inventory_at(&movement.to, &common)?;
    verify_registry(registry, &before, false)?;
    let mut args = vec!["--git-dir", common.as_str(), "worktree", "repair", "--"];
    for frozen in &registry.checkouts {
        let path = &frozen.destination_path;
        let observed = native_directory::inspect(Path::new(path))?;
        let admin = moved_path(&frozen.git_directory, &movement.from, &movement.to)?;
        if observed.identity != frozen.identity
            || native_directory::identity(Path::new(&admin))? != frozen.git_identity
        {
            return Err(invalid(
                "A Git checkout or administrative directory was replaced. Review its links before recovery.",
            ));
        }
        if !frozen.bare {
            if observed.marker_hash != frozen.marker_hash {
                require_link(path, &admin, &common)?;
            }
            args.push(path);
        }
    }
    git(&movement.to, &args)?;
    verify_registry(registry, &inventory(&movement.to)?, true)?;
    for checkout in registry.checkouts.iter().filter(|checkout| !checkout.bare) {
        let admin = moved_path(&checkout.git_directory, &movement.from, &movement.to)?;
        require_link(&checkout.destination_path, &admin, &common)?;
    }
    Ok(())
}

/// Checks a complete one-to-one inventory and allows stale path records only before Git repair.
fn verify_registry(frozen: &Registry, observed: &[Checkout], repaired: bool) -> io::Result<()> {
    if observed.len() != frozen.checkouts.len() {
        return Err(invalid("Git worktree registry changed during movement."));
    }
    for expected in &frozen.checkouts {
        let matches = observed
            .iter()
            .filter(|entry| {
                (same_path(&entry.path, &expected.destination_path)
                    || (!repaired && same_path(&entry.path, &expected.path)))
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
fn require_link(path: &str, admin: &str, common: &str) -> io::Result<()> {
    if !is_checkout_root(path)?
        || !same_path(&administrative_path(path)?, admin)
        || !same_path(&repository(path)?, common)
    {
        return Err(invalid("Git checkout links could not be verified."));
    }
    Ok(())
}
