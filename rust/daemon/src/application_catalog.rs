use std::io;
use std::path::Path;

use rusqlite::Row;
use serde_json::{Value, json};

use crate::cache_profile;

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
    let mut statement = database.prepare(
        "SELECT projects.id, projects.source_id, projects.path, projects.default_name,
           projects.display_name, projects.is_hidden, projects.preferences_json, projects.created_at,
           projects.updated_at, projects.last_seen_at,
           COALESCE(NULLIF(MAX(MAX(COALESCE(threads.updated_at, '')),
             MAX(COALESCE(turns.completed_at, '')), MAX(COALESCE(turns.started_at, ''))), ''),
             projects.created_at) AS edited_at
         FROM projects
         LEFT JOIN threads ON threads.project_id = projects.id
         LEFT JOIN turns ON turns.thread_id = threads.id
         WHERE projects.kind = 'project'
         GROUP BY projects.id
         ORDER BY edited_at DESC, projects.path ASC",
    ).map_err(io::Error::other)?;
    let rows = statement.query_map([], project).map_err(io::Error::other)?;
    let values = rows
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(io::Error::other)?;
    Ok(Value::Array(values))
}

/// Projects an already persisted row without rewriting its settings or source.
fn project(row: &Row<'_>) -> rusqlite::Result<Value> {
    Ok(json!({
        "id": row.get::<_, String>(0)?,
        "sourceId": row.get::<_, Option<String>>(1)?,
        "path": row.get::<_, String>(2)?,
        "defaultName": row.get::<_, String>(3)?,
        "displayName": row.get::<_, Option<String>>(4)?,
        "isHidden": row.get::<_, i64>(5)? == 1,
        "preferences": object(row.get::<_, Option<String>>(6)?.as_deref()),
        "createdAt": row.get::<_, String>(7)?,
        "updatedAt": row.get::<_, String>(8)?,
        "lastSeenAt": row.get::<_, String>(9)?,
        "editedAt": row.get::<_, String>(10)?,
    }))
}

/// Metadata and launch configuration from a profile-owned source.
pub(crate) struct Source {
    pub id: String,
    pub kind: String,
    pub settings: Value,
    details: Value,
}

impl Source {
    /// Reads the cached catalogue without probing or launching a source.
    pub fn list(path: &Path) -> io::Result<Vec<Self>> {
        let database = cache_profile::read(path).map_err(io::Error::other)?;
        let mut statement = database.prepare(
            "SELECT sources.id, sources.kind, sources.name, sources.settings, sources.created_at,
               sources.updated_at, sources.last_detected_codex_version, sources.last_detected_codex_at,
               sources.last_detection_error,
               (SELECT COUNT(*) FROM projects WHERE projects.source_id = sources.id AND projects.kind = 'project')
             FROM sources
             ORDER BY sources.created_at ASC, sources.name ASC, sources.id ASC",
        ).map_err(io::Error::other)?;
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
        let version = row.get::<_, Option<String>>(6)?;
        let message = row.get::<_, Option<String>>(8)?;
        let status = if version.is_some() && message.is_none() {
            "ready"
        } else {
            "unavailable"
        };
        Ok(Self {
            id: row.get(0)?,
            kind: row.get(1)?,
            settings: object(row.get::<_, Option<String>>(3)?.as_deref()),
            details: json!({
                "name": row.get::<_, String>(2)?,
                "createdAt": row.get::<_, String>(4)?,
                "updatedAt": row.get::<_, String>(5)?,
                "associatedProjectCount": row.get::<_, i64>(9)?,
                "commandCandidates": [],
                "codex": {
                    "status": status, "version": version, "message": message,
                    "checkedAt": row.get::<_, Option<String>>(7)?.unwrap_or_default(),
                },
            }),
        })
    }
}

/// Drops malformed saved JSON instead of exposing it as a settings object.
fn object(encoded: Option<&str>) -> Value {
    encoded
        .and_then(|value| serde_json::from_str::<Value>(value).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}))
}
