use std::ffi::OsStr;
use std::path::Path;

use rusqlite::{Connection, TransactionBehavior};
use serde_json::{Value, json};

#[path = "support/application.rs"]
mod application;
use application::{Application, TemporaryProfile};

#[test]
fn test_project_tree_should_preserve_children_and_source_when_a_group_is_deleted() {
    let profile = TemporaryProfile::new();
    let mut app = open_desktop(&profile.0);
    let database = database(&profile.0);
    database.execute_batch(
        "INSERT INTO projects (id, source_id, source_key, path, default_name, created_at, updated_at, last_seen_at)
         SELECT 'project', id, id, '/project', 'Project', '2026-01-01', '2026-01-01', '2026-01-01' FROM sources;",
    ).unwrap();

    app.request(
        2,
        json!({ "type": "projectGroups.create", "name": " Parent ", "color": "teal" }),
    );
    let created = tree(&app, 2);
    assert_eq!(created["groups"][0]["name"], "Parent");
    assert_eq!(created["groups"][0]["color"], "teal");
    let parent = created["groups"][0]["id"].as_str().unwrap();
    app.request(
        3,
        json!({ "type": "projectGroups.create", "name": "Child", "parentGroupId": parent }),
    );
    let nested = tree(&app, 3);
    assert_eq!(nested["items"][1]["parentGroupId"], parent);

    app.request(
        4,
        json!({ "type": "projectGroups.assignProject", "projectId": "project", "groupId": parent }),
    );
    let assigned = tree(&app, 4);
    assert_eq!(
        assigned["items"][2],
        json!({
            "type": "project", "projectId": "project", "parentGroupId": parent, "sortOrder": 1,
        })
    );

    app.request(5, json!({ "type": "projectGroups.assignProject", "projectId": "project", "groupId": "missing" }));
    assert_eq!(app.receive()["notice"]["event"]["type"], "error");
    let error = app.receive();
    assert_eq!(error["id"], 5);
    assert_eq!(error["message"], "Project group does not exist.");

    app.request(
        6,
        json!({ "type": "projectGroups.delete", "groupId": parent }),
    );
    let promoted = tree(&app, 6);
    assert_eq!(promoted["groups"].as_array().unwrap().len(), 1);
    assert_eq!(promoted["groups"][0]["name"], "Child");
    assert_eq!(promoted["items"].as_array().unwrap().len(), 2);
    assert!(
        promoted["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| item["parentGroupId"].is_null())
    );
    app.request(7, json!({ "type": "projectGroups.list" }));
    assert_eq!(tree(&app, 7), promoted);
    let has_source: bool = database
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM projects JOIN sources ON sources.id = projects.source_id
           WHERE projects.id = 'project')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(has_source);
    app.expect_clean_shutdown();
}

#[test]
fn test_project_tree_should_merge_a_concurrent_group_patch_after_reserving_the_writer() {
    let profile = TemporaryProfile::new();
    let mut app = open_desktop(&profile.0);
    app.request(
        2,
        json!({ "type": "projectGroups.create", "name": "Before" }),
    );
    let created = tree(&app, 2);
    let id = created["groups"][0]["id"].as_str().unwrap();
    let mut database = database(&profile.0);
    let writer = database
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .unwrap();
    writer
        .execute(
            "UPDATE project_groups SET color = 'pink' WHERE id = ?1",
            [id],
        )
        .unwrap();

    app.request(
        3,
        json!({ "type": "projectGroups.update", "groupId": id, "patch": {
        "name": "After", "isCollapsed": false,
    } }),
    );
    app.request(4, json!({ "type": "settings.get" }));
    assert_eq!(
        app.receive()["id"],
        4,
        "reading settings must not wait for SQLite"
    );
    writer.commit().unwrap();
    let updated = tree(&app, 3);
    assert_eq!(updated["groups"][0]["name"], "After");
    assert_eq!(updated["groups"][0]["color"], "pink");
    assert_eq!(updated["groups"][0]["isCollapsed"], false);
    app.expect_clean_shutdown();
}

/// Simulates the normal desktop launch with a configured, deliberately unavailable worker.
fn open_desktop(profile: &Path) -> Application {
    let unavailable = profile.join("missing-runtime");
    let app = Application::spawn(
        profile,
        &[unavailable.as_os_str(), OsStr::new("backend.cjs")],
    );
    assert_eq!(app.receive()["ok"], true);
    app
}

/// Reads the same SQLite file using a separate connection.
fn database(profile: &Path) -> Connection {
    Connection::open(profile.join("opencodex-cache/opencodex-cache.sqlite")).unwrap()
}

/// Verifies the event and reply carry the identical tree snapshot.
fn tree(app: &Application, id: u64) -> Value {
    let notice = app.receive();
    let event = &notice["notice"]["event"];
    assert_eq!(event["type"], "projectGroups.updated", "{notice}");
    let reply = app.receive();
    assert_eq!(reply["id"], id);
    assert_eq!(reply["ok"], true);
    assert_eq!(reply["result"], event["snapshot"]);
    reply["result"].clone()
}
