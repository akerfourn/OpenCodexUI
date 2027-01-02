use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::Path;

use rusqlite::{Connection, OptionalExtension, Row};
use serde::{Deserialize, Serialize};

use crate::{application_wire::invalid, cache_profile};

const PROJECTS: &str =
    "SELECT id, source_id, created_at, COALESCE(NULLIF(display_name, ''), default_name) AS name
     FROM projects WHERE kind = 'project' AND source_id IS NOT NULL";

/// Chooses which projects a paired account can read.
#[derive(Clone, Copy, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) enum SharingMode {
    #[default]
    Selected,
    AllExceptExcluded,
}

/// Keeps the selections from both modes beside the existing pairing.
#[derive(Clone, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub(super) struct ProjectSharing {
    pub sharing_mode: SharingMode,
    pub share_command_details: bool,
    shared_projects: BTreeMap<String, ProjectGrant>,
    excluded_project_ids: BTreeSet<String>,
}

/// Binds a selective grant to the same project record and source.
#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ProjectGrant {
    pub source_id: String,
    pub created_at: String,
}

/// Contains the local catalogue fields needed for remote project validation.
pub(super) struct SharedProject {
    pub id: String,
    pub name: String,
    pub grant: ProjectGrant,
}

impl ProjectSharing {
    /// Applies an explicit sharing decision in the current mode.
    pub fn set_project(
        &mut self,
        cache: &Path,
        id: &str,
        expected_source: Option<&str>,
        enabled: bool,
    ) -> io::Result<()> {
        if self.sharing_mode == SharingMode::Selected && !enabled && expected_source.is_none() {
            self.shared_projects.remove(id);
            return Ok(());
        }
        let database = cache_profile::read(cache).map_err(io::Error::other)?;
        let project = find_project(&database, id)?
            .ok_or_else(|| invalid("Choose a project with an assigned source."))?;
        if expected_source.is_some_and(|source| source != project.grant.source_id) {
            return Err(invalid(
                "The project's source changed before sharing was updated.",
            ));
        }
        match (self.sharing_mode, enabled) {
            (SharingMode::Selected, true) => {
                self.shared_projects.insert(project.id, project.grant);
            }
            (SharingMode::Selected, false) => {
                self.shared_projects.remove(id);
            }
            (SharingMode::AllExceptExcluded, true) => {
                self.excluded_project_ids.remove(id);
            }
            (SharingMode::AllExceptExcluded, false) => {
                self.excluded_project_ids.insert(project.id);
            }
        }
        Ok(())
    }

    /// Resolves one authorized project against the current local catalogue.
    pub fn project(&self, database: &Connection, id: &str) -> io::Result<Option<SharedProject>> {
        Ok(find_project(database, id)?.filter(|project| self.allows(project)))
    }

    /// Includes projects added after pairing when the mode allows them.
    pub fn projects(&self, database: &Connection) -> io::Result<Vec<SharedProject>> {
        if self.sharing_mode == SharingMode::Selected && self.shared_projects.is_empty() {
            return Ok(Vec::new());
        }

        let mut statement = database
            .prepare(&format!("{PROJECTS} ORDER BY name, id"))
            .map_err(io::Error::other)?;
        let rows = statement
            .query_map([], read_project)
            .map_err(io::Error::other)?;
        let mut shared = Vec::new();
        for row in rows {
            let project = row.map_err(io::Error::other)?;
            if self.allows(&project) {
                shared.push(project);
            }
        }
        Ok(shared)
    }

    /// Reports the effective share state to the local project controls.
    pub fn shared_ids(&self, cache: &Path) -> Vec<String> {
        if self.sharing_mode == SharingMode::Selected && self.shared_projects.is_empty() {
            return Vec::new();
        }
        let Ok(database) = cache_profile::read(cache) else {
            return Vec::new();
        };
        let mut ids: Vec<_> = self
            .projects(&database)
            .unwrap_or_default()
            .into_iter()
            .map(|project| project.id)
            .collect();
        ids.sort_unstable();
        ids
    }

    /// Applies the current mode only to eligible catalogue entries.
    fn allows(&self, project: &SharedProject) -> bool {
        match self.sharing_mode {
            SharingMode::Selected => self.shared_projects.get(&project.id) == Some(&project.grant),
            SharingMode::AllExceptExcluded => !self.excluded_project_ids.contains(&project.id),
        }
    }
}

/// Resolves a registered project with a source, excluding personal discussions.
fn find_project(database: &Connection, id: &str) -> io::Result<Option<SharedProject>> {
    database
        .query_row(&format!("{PROJECTS} AND id = ?1"), [id], read_project)
        .optional()
        .map_err(io::Error::other)
}

/// Reads the project identity and its display label without exposing its path.
fn read_project(row: &Row<'_>) -> rusqlite::Result<SharedProject> {
    Ok(SharedProject {
        id: row.get(0)?,
        grant: ProjectGrant {
            source_id: row.get(1)?,
            created_at: row.get(2)?,
        },
        name: row.get(3)?,
    })
}
