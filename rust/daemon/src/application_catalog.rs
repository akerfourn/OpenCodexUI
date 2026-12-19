use std::io;
use std::path::Path;

use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior};
use serde_json::{Value, json};

use crate::cache_profile;
use crate::project_preferences;
use crate::source_paths::SourcePaths;

const SOURCE_CATALOG: &str =
    "SELECT sources.id, sources.kind, sources.name, sources.settings, sources.created_at,
            sources.updated_at, sources.last_detected_codex_version, sources.last_detected_codex_at,
            sources.last_detection_error,
            (SELECT COUNT(*) FROM projects WHERE projects.source_id = sources.id AND projects.kind = 'project')
     FROM sources
     ORDER BY sources.created_at ASC, sources.name ASC";

/// Reads source metadata and project counts in one snapshot for the desktop's live diagnostics.
pub(crate) fn source_records(database: &Connection) -> rusqlite::Result<Value> {
    let mut statement = database.prepare(SOURCE_CATALOG)?;
    let rows = statement.query_map([], |row| {
        Ok(json!({
            "associatedProjectCount": row.get::<_, i64>(9)?,
            "source": {
                "id": row.get::<_, String>(0)?, "kind": row.get::<_, String>(1)?,
                "name": row.get::<_, String>(2)?, "settings": row.get::<_, String>(3)?,
                "created_at": row.get::<_, String>(4)?, "updated_at": row.get::<_, String>(5)?,
                "last_detected_codex_version": row.get::<_, Option<String>>(6)?,
                "last_detected_codex_at": row.get::<_, Option<String>>(7)?,
                "last_detection_error": row.get::<_, Option<String>>(8)?,
            },
        }))
    })?;
    Ok(Value::Array(rows.collect::<rusqlite::Result<Vec<_>>>()?))
}

/// Reads the persisted source snapshots used by standalone clients.
pub(crate) fn sources(path: &Path, settings: &Value) -> io::Result<Value> {
    let values = Source::list(path)?
        .iter()
        .map(|source| source.snapshot(settings))
        .collect();
    Ok(Value::Array(values))
}

/// Produces the cached bootstrap events without probing a local executable.
pub(crate) fn bootstrap(path: &Path, settings: &Value, options: &Value) -> io::Result<[Value; 2]> {
    let sources = sources(path, settings)?;
    let projects = projects(path)?;
    let version = options["appVersion"].as_str();
    Ok([
        json!({
            "type": "app.bootstrap", "settings": settings, "sources": sources,
            "projectPath": options["projectPath"], "appVersion": version,
            "isPrerelease": version.is_some_and(|version| version.contains('-')),
        }),
        json!({ "type": "projects.updated", "projects": projects }),
    ])
}

/// Lists persisted projects with the same activity ordering and source identities as the desktop.
pub(crate) fn projects(path: &Path) -> io::Result<Value> {
    let database = cache_profile::read(path).map_err(io::Error::other)?;
    read_projects(&database).map_err(io::Error::other)
}

/// Refreshes the desktop catalogue, pruning only the legacy redundant-orphan rows.
pub(crate) fn refresh_projects(database: &mut Connection) -> Value {
    match refresh(database) {
        Ok(projects) => projects,
        Err(error) => {
            eprintln!("project cache read failed: {error}");
            json!([])
        }
    }
}

/// Keeps the orphan cleanup and catalogue read in the same writer transaction.
fn refresh(database: &mut Connection) -> rusqlite::Result<Value> {
    let transaction = database.transaction_with_behavior(TransactionBehavior::Immediate)?;
    transaction.execute(
        "DELETE FROM projects
         WHERE source_key = 'orphan'
           AND source_id IS NULL
           AND kind = 'project'
           AND display_name IS NULL
           AND is_hidden = 0
           AND preferences_json IS NULL
           AND NOT EXISTS (
             SELECT 1
             FROM threads
             WHERE threads.project_id = projects.id
           )
           AND NOT EXISTS (
             SELECT 1
             FROM project_commands
             WHERE project_commands.project_id = projects.id
           )
           AND NOT EXISTS (
             SELECT 1
             FROM project_tasks
             WHERE project_tasks.project_id = projects.id
           )
           AND NOT EXISTS (
             SELECT 1
             FROM project_command_rules
             WHERE project_command_rules.project_id = projects.id
           )
           AND NOT EXISTS (
             SELECT 1
             FROM project_command_rule_file_states
             WHERE project_command_rule_file_states.project_id = projects.id
           )
           AND NOT EXISTS (
             SELECT 1
             FROM project_tree_items
             WHERE project_tree_items.project_id = projects.id
               AND project_tree_items.parent_group_id IS NOT NULL
           )
           AND EXISTS (
             SELECT 1
             FROM projects AS source_projects
             INNER JOIN sources
               ON sources.id = source_projects.source_id
             WHERE source_projects.path = projects.path
               AND source_projects.source_id IS NOT NULL
               AND source_projects.source_key <> 'orphan'
           )",
        [],
    )?;
    let projects = read_projects(&transaction)?;
    transaction.commit()?;
    Ok(projects)
}

const PROJECT_COLUMNS: &str =
    "SELECT projects.id, projects.source_id, projects.path, projects.default_name,
           projects.display_name, projects.is_hidden, projects.preferences_json, projects.created_at,
           projects.updated_at, projects.last_seen_at,
           COALESCE(NULLIF(MAX(MAX(COALESCE(threads.updated_at, '')),
             MAX(COALESCE(turns.completed_at, '')), MAX(COALESCE(turns.started_at, ''))), ''),
             projects.created_at) AS edited_at, projects.kind
         FROM projects
         LEFT JOIN threads ON threads.project_id = projects.id
         LEFT JOIN turns ON turns.thread_id = threads.id";

/// Reads the persisted project catalogue from an existing connection.
pub(crate) fn read_projects(database: &Connection) -> rusqlite::Result<Value> {
    read_project_kind(database, "project")
}

/// Keeps conversation-owned environments out of the Home project catalogue.
pub(crate) fn read_discussion_environments(database: &Connection) -> rusqlite::Result<Value> {
    read_project_kind(database, "discussion")
}

/// Projects the requested kind using the same persisted activity ordering.
fn read_project_kind(database: &Connection, kind: &str) -> rusqlite::Result<Value> {
    let mut statement = database.prepare(&format!(
        "{PROJECT_COLUMNS} WHERE projects.kind = ?1
         GROUP BY projects.id ORDER BY edited_at DESC, projects.path ASC",
    ))?;
    let rows = statement.query_map([kind], project)?;
    let values = rows.collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(Value::Array(values))
}

/// Reads the reviewed project or discussion environment within the caller's transaction.
pub(crate) fn project_by_id(database: &Connection, id: &str) -> rusqlite::Result<Option<Value>> {
    database
        .query_row(
            &format!("{PROJECT_COLUMNS} WHERE projects.id = ?1 GROUP BY projects.id"),
            [id],
            project,
        )
        .optional()
}

/// Projects an already persisted row without rewriting its settings or source.
fn project(row: &Row<'_>) -> rusqlite::Result<Value> {
    let mut result = json!({
        "id": row.get::<_, String>(0)?,
        "sourceId": row.get::<_, Option<String>>(1)?,
        "path": row.get::<_, String>(2)?,
        "defaultName": row.get::<_, String>(3)?,
        "displayName": row.get::<_, Option<String>>(4)?,
        "isHidden": row.get::<_, i64>(5)? == 1,
        "preferences": project_preferences::parse(row.get::<_, Option<String>>(6)?.as_deref()),
        "createdAt": row.get::<_, String>(7)?,
        "updatedAt": row.get::<_, String>(8)?,
        "lastSeenAt": row.get::<_, String>(9)?,
        "editedAt": row.get::<_, String>(10)?,
    });
    if row.get::<_, String>(11)? == "discussion" {
        result["kind"] = json!("discussion");
    }
    Ok(result)
}

/// Metadata and launch configuration from a profile-owned source.
pub(crate) struct Source {
    pub id: String,
    pub kind: String,
    pub settings: Value,
    details: Value,
}

impl Source {
    /// Selects the path namespace before opening a source or interpreting a workspace path.
    pub fn paths(&self) -> io::Result<SourcePaths> {
        SourcePaths::for_settings(&self.kind, &self.settings)
    }

    /// Identifies sources whose filesystem is reached exclusively through their Codex server.
    pub fn is_remote(&self) -> bool {
        self.paths().is_ok_and(|paths| paths == SourcePaths::Posix)
    }

    /// Reports whether source paths are explicitly shared with the host.
    pub fn has_local_access(&self) -> bool {
        self.paths().is_ok_and(|paths| paths == SourcePaths::Host)
    }

    /// Captures the transport identity separately from mutable display preferences.
    pub fn connection_key(&self) -> Value {
        connection_key(&self.kind, &self.settings)
    }

    /// Rejects results from an endpoint whose saved launch settings changed during an operation.
    pub fn verify_current(&self, database: &Connection) -> io::Result<()> {
        let current = database
            .query_row(
                "SELECT kind,settings FROM sources WHERE id=?",
                [&self.id],
                |row| {
                    let kind: String = row.get(0)?;
                    let settings: Option<String> = row.get(1)?;
                    Ok(connection_key(&kind, &object(settings.as_deref())))
                },
            )
            .optional()
            .map_err(io::Error::other)?;
        if current.as_ref() != Some(&self.connection_key()) {
            return Err(crate::application_wire::invalid(
                "The Codex source configuration changed during the operation.",
            ));
        }
        Ok(())
    }

    /// Reads the cached catalogue without probing or launching a source.
    pub fn list(path: &Path) -> io::Result<Vec<Self>> {
        let database = cache_profile::read(path).map_err(io::Error::other)?;
        let mut statement = database.prepare(SOURCE_CATALOG).map_err(io::Error::other)?;
        let rows = statement
            .query_map([], Self::read_row)
            .map_err(io::Error::other)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(io::Error::other)
    }

    /// Selects an explicit source or the profile's default without substituting a missing ID.
    pub fn select(path: &Path, requested: Option<&str>, settings: &Value) -> io::Result<Self> {
        let mut sources = Self::list(path)?.into_iter();
        let source = match requested.or_else(|| settings["defaultSourceId"].as_str()) {
            Some(id) if id != "default" || requested.is_some() => {
                sources.find(|source| source.id == id)
            }
            _ => sources.next(),
        };
        source.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "The configured Codex source was not found.",
            )
        })
    }

    /// Returns the profile-owned portion of the source contract before a live status probe.
    pub fn snapshot(&self, preferences: &Value) -> Value {
        let mut source = self.details.clone();
        source["id"] = json!(self.id);
        source["kind"] = json!(self.kind);
        source["settings"] = self.settings.clone();
        source["resolvedCommand"] = if self.kind == "local" {
            preferences["codexCommand"].clone()
        } else {
            self.settings
                .get("command")
                .or_else(|| self.settings.get("codexCommand"))
                .cloned()
                .unwrap_or(Value::Null)
        };
        source["codexUpdate"] = json!({
            "supported": false, "updateAvailable": false,
            "latestVersion": preferences["codexReleaseCheck"]["latestVersion"],
            "checkedAt": preferences["codexReleaseCheck"]["checkedAt"],
            "message": null,
        });
        source
    }

    /// Keeps launch settings separate from computed display fields.
    fn read_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        let kind: String = row.get(1)?;
        let version = row.get::<_, Option<String>>(6)?;
        let checked_at = row.get::<_, Option<String>>(7)?;
        let message = row.get::<_, Option<String>>(8)?;
        let status = crate::native_source_detection::cached_status(
            version.as_deref(),
            message.as_deref(),
            checked_at.as_deref(),
        );
        Ok(Self {
            id: row.get(0)?,
            kind,
            settings: object(row.get::<_, Option<String>>(3)?.as_deref()),
            details: json!({
                "name": row.get::<_, String>(2)?,
                "createdAt": row.get::<_, String>(4)?,
                "updatedAt": row.get::<_, String>(5)?,
                "associatedProjectCount": row.get::<_, i64>(9)?,
                "commandCandidates": [],
                "codex": {
                    "status": status, "version": version, "message": message,
                    "checkedAt": checked_at.unwrap_or_default(),
                },
            }),
        })
    }
}

/// Pins the endpoint and any additional settings that require a fresh connection.
pub(crate) fn connection_key(kind: &str, settings: &Value) -> Value {
    match kind {
        "local" => {
            let resources = &settings["resources"];
            let default = resources["priority"] == "normal"
                && resources.get("cpuLimitPercent").is_some_and(Value::is_null);
            let effective = if default { &Value::Null } else { resources };
            json!([kind, effective])
        }
        "custom" => json!([
            kind,
            settings["command"],
            settings["hasLocalAccess"] == true
        ]),
        _ => endpoint_key(kind, settings),
    }
}

/// Identifies the engine independently of resource limits and the local access setting.
pub(crate) fn endpoint_key(kind: &str, settings: &Value) -> Value {
    match kind {
        "wsl" => json!([kind, settings["distro"], settings["codexCommand"]]),
        "ssh" => json!([
            kind,
            settings["host"],
            settings["user"],
            settings["port"],
            settings["identityFile"],
            settings["codexCommand"]
        ]),
        "local" => json!([kind]),
        _ => json!([kind, settings["command"]]),
    }
}

/// Drops malformed saved JSON instead of exposing it as a settings object.
fn object(encoded: Option<&str>) -> Value {
    encoded
        .and_then(|value| serde_json::from_str::<Value>(value).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}))
}
