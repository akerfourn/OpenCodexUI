use std::io;
use std::path::Path;

use rusqlite::{Connection, TransactionBehavior, params};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::application_catalog::Source;
use crate::application_wire::invalid;
use crate::native_git_worktrees::{
    inventory, literal_directory, parse_inventory, repository, same_path,
};
use crate::native_profile;
use crate::native_runtime::{Connected, Context, required};
use crate::native_workspace;
use crate::native_worktrees::{changed, find_primary};
use crate::source_files;

/// Registers independently verified Git checkouts while leaving existing catalogue identities intact.
pub(crate) fn execute(
    context: &Context,
    database: &mut Connection,
    request: &Value,
) -> io::Result<Value> {
    let project = required(request, "projectId")?;
    let source = required(request, "sourceId")?;
    let owner = Source::select(&context.cache, Some(source), &context.settings)?;
    let paths = owner.paths()?;
    let (primary, checkout) = find_primary(database, project, source)?;
    paths.validate(&checkout)?;
    let remote = owner
        .is_remote()
        .then(|| context.connect(Some(source), false, false, false))
        .transpose()?;
    owner.verify_current(database)?;
    let (candidates, mut skipped) = discovery_candidates(&checkout, remote.as_ref())?;
    let transaction = database
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(io::Error::other)?;
    owner.verify_current(&transaction)?;
    let unchanged = transaction
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM project_workspaces WHERE id=? AND project_id=?
        AND source_id=? AND path=? AND is_primary=1 AND removed_at IS NULL)",
            params![primary, project, source, checkout],
            |row| row.get::<_, bool>(0),
        )
        .map_err(io::Error::other)?;
    if !unchanged {
        return Err(invalid("The primary workspace changed during discovery."));
    }
    for path in candidates {
        if let Some(reason) = discovery_conflict(&transaction, project, source, &path)? {
            if reason != "known" {
                skipped.push(json!({"path": path, "reason": reason}));
            }
            continue;
        }
        transaction
            .execute(
                "INSERT INTO project_workspaces (id,project_id,source_id,source_key,path,name)
            VALUES (?1,?2,?3,?3,?4,?5)",
                params![
                    Uuid::new_v4().to_string(),
                    project,
                    source,
                    path,
                    native_profile::path_name(&path)
                ],
            )
            .map_err(io::Error::other)?;
    }
    transaction.commit().map_err(io::Error::other)?;
    changed(context, project, source)?;
    Ok(
        json!({"workspaces": native_workspace::list(database, project).map_err(io::Error::other)?, "skipped": skipped}),
    )
}

/// Checks that every candidate is a literal directory registered with the primary repository.
fn discovery_candidates(
    checkout: &str,
    remote: Option<&Connected<'_>>,
) -> io::Result<(Vec<String>, Vec<Value>)> {
    let directory = |path: &str| match remote {
        Some(client) => source_files::literal_directory(client, path),
        None => literal_directory(Path::new(path)),
    };
    let repository_at = |path: &str| match remote {
        Some(client) => {
            let common = crate::native_tools::remote_git(
                client,
                path,
                &["rev-parse", "--path-format=absolute", "--git-common-dir"],
            )?;
            client
                .paths
                .normalize(common.trim_end_matches(['\r', '\n']))
        }
        None => repository(path),
    };
    let same = |left: &str, right: &str| match remote {
        Some(client) => client.paths.same(left, right).unwrap_or(false),
        None => same_path(left, right),
    };
    directory(checkout)?;
    let common = repository_at(checkout)?;
    let entries = match remote {
        Some(client) => parse_inventory(
            &crate::native_tools::remote_git(
                client,
                checkout,
                &["worktree", "list", "--porcelain", "-z"],
            )?,
            client.paths,
        )?,
        None => inventory(checkout)?,
    };
    let mut skipped = Vec::new();
    let mut candidates = Vec::new();
    for entry in entries {
        if same(&entry.path, checkout) {
            continue;
        }
        if entry.unavailable || directory(&entry.path).is_err() {
            skipped.push(json!({"path": entry.path, "reason": "unavailable"}));
        } else if !repository_at(&entry.path).is_ok_and(|directory| same(&directory, &common)) {
            skipped.push(json!({"path": entry.path, "reason": "repositoryMismatch"}));
        } else {
            candidates.push(entry.path);
        }
    }
    Ok((candidates, skipped))
}

/// Classifies existing journal or catalogue ownership inside the writer transaction.
fn discovery_conflict(
    database: &Connection,
    project: &str,
    source: &str,
    path: &str,
) -> io::Result<Option<String>> {
    database.query_row("SELECT CASE
         WHEN EXISTS(SELECT 1 FROM workspace_creations WHERE source_id=?1 AND destination_path=?2) THEN 'creationPending'
         WHEN EXISTS(SELECT 1 FROM project_workspaces WHERE source_id=?1 AND path=?2 AND project_id<>?3) THEN 'anotherProject'
         WHEN EXISTS(SELECT 1 FROM project_workspaces WHERE source_id=?1 AND path=?2 AND removed_at IS NOT NULL) THEN 'removed'
         WHEN EXISTS(SELECT 1 FROM project_workspaces WHERE source_id=?1 AND path=?2) THEN 'known'
         ELSE NULL END", params![source,path,project], |row| row.get(0)).map_err(io::Error::other)
}
