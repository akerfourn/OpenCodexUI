use std::{fs, path::Path};

use rusqlite::{Connection, params};
use serde_json::json;

#[path = "support/application.rs"]
mod application;

use application::{Application, TemporaryProfile};

#[test]
fn test_native_cache_should_protect_pending_discussions_written_by_the_previous_schema() {
    let profile = TemporaryProfile::new();
    let (writer, source) = historical_profile(&profile.0, 56);
    add_project(&writer, &source, "personal", "/discussion");
    writer.execute("UPDATE projects SET kind='discussion',discussion_key='historic-draft' WHERE id='personal'", []).unwrap();
    writer
        .execute(
            "INSERT INTO project_workspaces(id,project_id,source_id,source_key,path,is_primary)
        VALUES('primary','personal',?1,?1,'/discussion',1)",
            [&source],
        )
        .unwrap();
    let reserve = "INSERT INTO workspace_execution_reservations(id,workspace_id,project_id,source_id,cwd,state)
        VALUES(?1,'primary','personal',?2,'/discussion','uncertain')";
    writer
        .execute(reserve, params!["legacy-reservation", source])
        .unwrap();

    let mut app = Application::spawn(&profile.0, &[]);
    assert_eq!(app.receive()["ok"], true);
    let refused = writer
        .execute(reserve, params!["competing-reservation", source])
        .unwrap_err();
    assert!(
        refused
            .to_string()
            .contains("Discussion creation is already reserved")
    );
    let remaining: String = writer
        .query_row(
            "SELECT id FROM workspace_execution_reservations WHERE project_id='personal'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(remaining, "legacy-reservation");
    app.expect_clean_shutdown();
}

#[test]
fn test_native_cache_should_upgrade_concurrent_openers_and_preserve_uncheckpointed_rows() {
    let profile = TemporaryProfile::new();
    let (writer, source) = historical_profile(&profile.0, 52);
    add_project(&writer, &source, "historic-project", "/historic");
    writer.execute(
        "INSERT INTO project_workspaces (id, project_id, source_id, source_key, path, is_primary)
         VALUES ('primary','historic-project',?1,?1,'/historic',1),
                ('secondary','historic-project',?1,?1,'/secondary',0)",
        [&source],
    ).unwrap();
    writer.execute(
        "INSERT INTO workspace_removals (id, workspace_id, project_id, source_id, primary_workspace_id,
         project_path, workspace_path, repository_path, state)
         VALUES ('removal','secondary','historic-project',?1,'primary','/historic','/secondary',
                 '/historic/.git','uncertain')",
        [&source],
    ).unwrap();
    let wal = profile.0.join("opencodex-cache/opencodex-cache.sqlite-wal");
    assert!(std::fs::metadata(wal).unwrap().len() > 0);

    let mut first = Application::spawn(&profile.0, &[]);
    let mut second = Application::spawn(&profile.0, &[]);
    for app in [&mut first, &mut second] {
        let opened = app.receive();
        assert_eq!(opened["ok"], true, "{opened}");
        assert_eq!(opened["result"]["defaultSourceId"], source);
        app.request(2, json!({"type":"projects.list"}));
        let event = app.receive();
        let projects = &event["notice"]["event"]["projects"];
        assert_eq!(projects[0]["id"], "historic-project", "{event}");
        assert_eq!(projects[0]["sourceId"], source);
        assert_eq!(app.receive()["result"], *projects);
    }

    let removal = writer
        .query_row(
            "SELECT workspace_id, state, force FROM workspace_removals WHERE id='removal'",
            [],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(removal, ("secondary".into(), "uncertain".into(), 0));
    let migrations = writer
        .query_row(
            "SELECT COUNT(*) FROM schema_migrations WHERE version BETWEEN 53 AND 58",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap();
    assert_eq!(migrations, 6);
    let reserved = writer
        .execute(
            "UPDATE project_workspaces SET path='/elsewhere' WHERE id='secondary'",
            [],
        )
        .unwrap_err();
    assert!(reserved.to_string().contains("pending removal"));
    let history = writer
        .query_row(
            "SELECT COUNT(*) FROM workspace_transition_history",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap();
    assert_eq!(history, 0);
    first.expect_clean_shutdown();
    second.expect_clean_shutdown();
}

#[test]
fn test_native_cache_should_roll_back_each_schema_change_when_a_later_step_cannot_finish() {
    let profile = TemporaryProfile::new();
    let (writer, source) = historical_profile(&profile.0, 54);
    add_project(&writer, &source, "first", "/first");
    add_project(&writer, &source, "second", "/second");
    writer
        .execute_batch(
            "ALTER TABLE projects ADD COLUMN discussion_key TEXT;
         UPDATE projects SET discussion_key='duplicate';",
        )
        .unwrap();

    let mut app = Application::spawn(&profile.0, &[]);
    assert_eq!(app.receive()["ok"], true);
    app.request(2, json!({"type":"projects.list"}));
    let reply = app.receive();
    assert_eq!(reply["ok"], false, "{reply}");
    app.expect_clean_shutdown();

    let version = writer
        .query_row("SELECT MAX(version) FROM schema_migrations", [], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap();
    let force_columns = writer
        .query_row(
            "SELECT COUNT(*) FROM pragma_table_info('workspace_removals') WHERE name='force'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap();
    let projects = writer
        .query_row(
            "SELECT COUNT(*) FROM projects WHERE discussion_key='duplicate'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap();
    assert_eq!((version, force_columns, projects), (54, 0, 2));
}

#[test]
fn test_native_cache_should_import_legacy_wal_without_replacing_the_original() {
    let profile = TemporaryProfile::new();
    let (writer, source) = historical_profile(&profile.0, 55);
    drop(writer);
    let legacy_directory = profile.0.join("cache");
    let legacy = legacy_directory.join("opencodex-cache.sqlite");
    let target = profile.0.join("opencodex-cache/opencodex-cache.sqlite");
    fs::create_dir(&legacy_directory).unwrap();
    fs::rename(&target, &legacy).unwrap();
    let writer = Connection::open(&legacy).unwrap();
    writer.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
    add_project(&writer, &source, "in-wal", "/wal-project");
    assert!(
        fs::metadata(legacy_directory.join("opencodex-cache.sqlite-wal"))
            .unwrap()
            .len()
            > 0
    );

    let mut first = Application::spawn(&profile.0, &[]);
    let mut second = Application::spawn(&profile.0, &[]);
    for app in [&mut first, &mut second] {
        let opened = app.receive();
        assert_eq!(opened["ok"], true, "{opened}");
        assert_eq!(opened["result"]["defaultSourceId"], source);
        app.request(2, json!({"type":"projects.list"}));
        let projects = app.receive();
        assert_eq!(
            projects["notice"]["event"]["projects"][0]["id"], "in-wal",
            "{projects}"
        );
        assert_eq!(app.receive()["ok"], true);
    }
    let restored = Connection::open(&target).unwrap();
    let now = restored
        .query_row("SELECT MAX(version) FROM schema_migrations", [], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap();
    let old = writer
        .query_row("SELECT MAX(version) FROM schema_migrations", [], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap();
    assert_eq!((now, old), (58, 55));
    assert!(legacy.exists());
    first.expect_clean_shutdown();
    second.expect_clean_shutdown();
}

/// Reconstructs the exact earlier layout from the generated shared release schema.
fn historical_profile(profile: &Path, version: i64) -> (Connection, String) {
    let mut app = Application::spawn(profile, &[]);
    let opened = app.receive();
    let source = opened["result"]["defaultSourceId"]
        .as_str()
        .unwrap()
        .to_owned();
    app.expect_clean_shutdown();

    let database =
        Connection::open(profile.join("opencodex-cache/opencodex-cache.sqlite")).unwrap();
    database
        .pragma_update(None, "wal_autocheckpoint", 0)
        .unwrap();
    database
        .execute_batch("DROP TABLE chat_send_receipts; DROP TRIGGER protect_discussion_creation;")
        .unwrap();
    if version < 56 {
        database
            .execute_batch(
                "DROP INDEX projects_discussion_key;
         ALTER TABLE projects DROP COLUMN discussion_thread_id;
         ALTER TABLE projects DROP COLUMN discussion_creation_cancelled;
         ALTER TABLE projects DROP COLUMN discussion_key;
         ALTER TABLE projects DROP COLUMN kind;",
            )
            .unwrap();
    }
    if version < 54 {
        remove_deferred_schema(&database);
    } else if version == 54 {
        database
            .execute_batch("ALTER TABLE workspace_removals DROP COLUMN force;")
            .unwrap();
    }
    database
        .execute(
            "DELETE FROM schema_migrations WHERE version > ?1",
            [version],
        )
        .unwrap();
    (database, source)
}

/// Recreates the pre-queue table and retains the guards used by legacy mutations.
fn remove_deferred_schema(database: &Connection) {
    let triggers = {
        let mut statement = database.prepare(
            "SELECT name, sql FROM sqlite_schema WHERE type='trigger' AND sql LIKE '%workspace_removals%'",
        ).unwrap();
        statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    };
    for (name, _) in &triggers {
        database
            .execute_batch(&format!("DROP TRIGGER \"{name}\""))
            .unwrap();
    }
    database
        .execute_batch(
            "DROP TABLE workspace_transition_history;
         DROP TABLE workspace_removals;
         CREATE TABLE workspace_removals (
            id TEXT PRIMARY KEY,
            workspace_id TEXT NOT NULL UNIQUE REFERENCES project_workspaces(id) ON DELETE RESTRICT,
            project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE RESTRICT,
            source_id TEXT NOT NULL,
            primary_workspace_id TEXT NOT NULL REFERENCES project_workspaces(id) ON DELETE RESTRICT,
            project_path TEXT NOT NULL,
            workspace_path TEXT NOT NULL,
            repository_path TEXT NOT NULL,
            state TEXT NOT NULL CHECK(state IN ('preparing', 'submitting', 'uncertain')),
            git_exit_code INTEGER,
            UNIQUE(source_id, repository_path)
         );",
        )
        .unwrap();
    for (_, sql) in triggers {
        database.execute_batch(&sql).unwrap();
    }
}

/// Inserts a project using the already persisted source identity of the historical profile.
fn add_project(database: &Connection, source: &str, id: &str, path: &str) {
    database.execute(
        "INSERT INTO projects (id, source_id, source_key, path, default_name, created_at, updated_at, last_seen_at)
         VALUES (?1, ?2, ?2, ?3, 'Existing project', '2026-01-01', '2026-01-01', '2026-01-01')",
        params![id, source, path],
    ).unwrap();
}
