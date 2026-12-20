use rusqlite::Connection;
use serde_json::{Value, json};

use super::{LAST_SUPPORTED, LEDGER, apply, supported_version};
use crate::cache_profile::recorded_version;

const CURRENT_SCHEMA: &str =
    include_str!("../../../../packages/opencodex-cache/schema/current.sql");

#[test]
fn test_native_migrations_should_match_the_fresh_schema_when_replaying_all_versions() {
    let migrated = Connection::open_in_memory().unwrap();
    migrated.execute_batch(LEDGER).unwrap();
    advance(&migrated, LAST_SUPPORTED);

    let (source_id, _, _) = source_settings(&migrated, "Default");
    assert!(uuid::Uuid::parse_str(&source_id).is_ok());
    let fresh = Connection::open_in_memory().unwrap();
    fresh
        .execute_batch(&CURRENT_SCHEMA.replace("__OPENCODEX_DEFAULT_SOURCE_ID__", &source_id))
        .unwrap();

    let migrated_schema = definitions(&migrated);
    let fresh_schema = definitions(&fresh);
    assert_eq!(migrated_schema.len(), fresh_schema.len());
    for (migrated, fresh) in migrated_schema.iter().zip(&fresh_schema) {
        assert_eq!(migrated, fresh, "schema object {}", fresh.0);
    }
    assert_eq!(recorded_version(&migrated).unwrap(), Some(LAST_SUPPORTED));
    assert_eq!(
        source_settings(&migrated, "Default"),
        source_settings(&fresh, "Default")
    );
    require_integrity(&migrated);
}

#[test]
fn test_project_rekey_should_keep_every_reference_when_merging_historic_aliases() {
    let database = Connection::open_in_memory().unwrap();
    database.execute_batch(LEDGER).unwrap();
    advance(&database, 15);
    database.execute_batch(
        "UPDATE sources SET id='source-a' WHERE name='Default';
         INSERT INTO projects (id,source_id,source_key,path,default_name,display_name,is_hidden,
                               preferences_json,created_at,updated_at,last_seen_at)
         VALUES
           ('v15-first','source-a','source-a','/srv//old/../Repo','Old','My repo',0,'{}','2025-01-01','2025-02-01','2025-02-01'),
           ('v15-alias','source-a','source-a','/srv/./Repo','Alias',NULL,1,NULL,'2025-01-02','2025-03-01','2025-03-01'),
           ('blank-path',NULL,'orphan','','Legacy draft','Keep',0,NULL,'2025-01-01','2025-01-01','2025-01-01');
         INSERT INTO threads (id,source_id,project_id,cwd,title) VALUES
           ('conversation','source-a','v15-alias','/srv/Repo','Keep this conversation'),
           ('orphan-conversation',NULL,'blank-path',NULL,'Keep this draft');
         INSERT INTO turns (id,thread_id,raw_json,updated_at)
         VALUES ('turn-1','conversation','{\"items\":[]}','2025-03-01');
         INSERT INTO project_commands (id,project_id,name,command,allow_parallel,created_at,updated_at,sort_order)
         VALUES ('build','v15-first','Build','make',1,'2025-01-01','2025-01-01',2);
         INSERT INTO project_tasks (id,project_id,title,created_at,updated_at)
         VALUES ('task','v15-alias','Run the build','2025-01-01','2025-01-01');",
    ).unwrap();

    advance(&database, LAST_SUPPORTED);

    let expected_id = "e7830bb1188e917749f12089771df6535dc2fa80f796dafc79537a5387dfa60e";
    let project = database.query_row(
        "SELECT id,default_name,display_name,is_hidden,updated_at FROM projects WHERE path='/srv/Repo'",
        [],
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?,
                 row.get::<_, bool>(3)?, row.get::<_, String>(4)?)),
    ).unwrap();
    assert_eq!(
        project,
        (
            expected_id.into(),
            "Repo".into(),
            "My repo".into(),
            true,
            "2025-03-01".into()
        )
    );
    let references: String = database
        .query_row(
            "SELECT json_object(
            'thread',t.project_id,'workspace',t.current_workspace_id,'turn',u.id,
            'command',c.project_id,'commandMode',c.execution_mode,'task',q.project_id,
            'orphan',(SELECT project_id FROM threads WHERE id='orphan-conversation')
         ) FROM threads t JOIN turns u ON u.thread_id=t.id
         JOIN project_commands c ON c.project_id=t.project_id
         JOIN project_tasks q ON q.project_id=t.project_id WHERE t.id='conversation'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&references).unwrap(),
        json!({
            "thread":expected_id,"workspace":format!("primary:{expected_id}"),"turn":"turn-1",
            "command":expected_id,"commandMode":"parallel","task":expected_id,"orphan":"blank-path"
        })
    );
    require_integrity(&database);
}

#[test]
fn test_source_migration_should_keep_the_custom_command_when_upgrading_old_source_columns() {
    let database = Connection::open_in_memory().unwrap();
    database.execute_batch(LEDGER).unwrap();
    advance(&database, 4);
    database.execute_batch(
        "DROP TABLE sources;
         CREATE TABLE sources (id TEXT PRIMARY KEY,kind TEXT NOT NULL,name TEXT NOT NULL,
            command_mode TEXT,command TEXT,created_at TEXT NOT NULL,updated_at TEXT NOT NULL);
         INSERT INTO sources VALUES
            ('default','local','Default','auto',NULL,'2025-01-01','2025-01-02'),
            ('my-source','local','Pinned command','custom',' codex --fixed ', '2025-01-01','2025-01-02');
         INSERT INTO projects (id,source_id,source_key,path,default_name,created_at,updated_at,last_seen_at)
         VALUES ('historic-project','default','default','/project','Old','2025-01-01','2025-01-01','2025-01-01');
         INSERT INTO threads (id,source_id,project_id,cwd,title)
         VALUES ('historic-thread','default','historic-project','/project','Keep this thread');"
    ).unwrap();

    advance(&database, LAST_SUPPORTED);

    let (source, thread_source, project_source) = database
        .query_row(
            "SELECT s.id,t.source_id,p.source_id FROM sources s CROSS JOIN threads t
         JOIN projects p ON p.id=t.project_id WHERE s.name='Default'",
            [],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .unwrap();
    assert!(uuid::Uuid::parse_str(&source).is_ok());
    assert_eq!(source, thread_source);
    assert_eq!(source, project_source);
    let expected_settings = json!({
        "commandMode":"custom","command":"codex --fixed","hasLocalAccess":true,
        "color":"blue","openFolderCommand":null,"openFileCommand":null
    });
    let (id, kind, settings) = source_settings(&database, "Pinned command");
    assert_eq!(
        (id, kind, settings),
        ("my-source".into(), "custom".into(), expected_settings)
    );
    require_integrity(&database);
}

#[test]
fn test_cache_migration_should_reject_an_incomplete_ledger_with_existing_data() {
    let database = Connection::open_in_memory().unwrap();
    database.execute_batch(LEDGER).unwrap();
    assert_eq!(supported_version(&database).unwrap(), Some(0));

    database
        .execute_batch(
            "CREATE TABLE sqliteX_owner_data (message TEXT);
        INSERT INTO sqliteX_owner_data VALUES ('preserve');",
        )
        .unwrap();
    assert_eq!(supported_version(&database).unwrap(), None);

    let known = Connection::open_in_memory().unwrap();
    known.execute_batch(LEDGER).unwrap();
    known
        .execute_batch("INSERT INTO schema_migrations VALUES (1,'first'), (3,'third');")
        .unwrap();
    assert_eq!(supported_version(&known).unwrap(), None);
}

/// Uses the same transaction and checked steps as the file upgrades.
fn advance(database: &Connection, target: i64) {
    let current = recorded_version(database).unwrap().unwrap_or(0);
    let transaction = database.unchecked_transaction().unwrap();
    for version in (current + 1)..=target {
        apply(&transaction, version)
            .unwrap_or_else(|error| panic!("schema migration {version}: {error}"));
    }
    transaction.commit().unwrap();
}

/// Compares SQLite's stored definitions while tolerating keyword alignment and indentation.
fn definitions(database: &Connection) -> Vec<(String, String, String, String)> {
    let mut statement = database
        .prepare(
            "SELECT name,type,tbl_name,sql FROM sqlite_schema WHERE sql IS NOT NULL ORDER BY name",
        )
        .unwrap();
    statement
        .query_map([], |row| {
            let sql: String = row.get(3)?;
            let mut quoted = false;
            let normalized = sql
                .chars()
                .filter(|character| {
                    if *character == '\'' {
                        quoted = !quoted;
                    }
                    quoted || !character.is_whitespace()
                })
                .collect();
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, normalized))
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

/// Reads saved source settings with the target kind and ID.
fn source_settings(database: &Connection, name: &str) -> (String, String, Value) {
    let (id, kind, settings) = database
        .query_row(
            "SELECT id,kind,settings FROM sources WHERE name=?1",
            [name],
            |row| Ok((row.get(0)?, row.get(1)?, row.get::<_, String>(2)?)),
        )
        .unwrap();
    (id, kind, serde_json::from_str(&settings).unwrap())
}

/// Verifies every persisted foreign key after the historical table rebuilds.
fn require_integrity(database: &Connection) {
    let mut check = database.prepare("PRAGMA foreign_key_check").unwrap();
    assert!(check.query([]).unwrap().next().unwrap().is_none());
}
