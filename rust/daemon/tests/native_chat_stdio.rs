use std::fs;
use std::path::Path;
use std::process::Command;

use rusqlite::{Connection, params};
use serde_json::{Value, json};

#[path = "support/application.rs"]
mod application;
use application::{Application, TemporaryProfile};

#[test]
fn test_desktop_should_complete_a_primary_project_chat_with_the_rust_backend_alone() {
    let profile = TemporaryProfile::new();
    let (source, path) = prepare_profile(&profile.0);
    let mut app = Application::spawn_with_startup(&profile.0, &[], true);
    assert_eq!(app.receive()["result"]["defaultSourceId"], source);
    app.request(2, json!({"type": "app.bootstrap"}));
    let (reply, events) = until_reply(&app, 2);
    assert_eq!(reply["ok"], true, "{reply}");
    assert!(
        events.iter().any(
            |event| event["type"] == "projects.updated" && event["projects"][0]["path"] == path
        )
    );
    assert!(events.iter().any(|event| event["type"] == "models.updated" && event["models"][0]["id"] == "fixture"));

    app.request(
        3,
        json!({"type": "projects.open", "projectPath": path, "sourceId": source}),
    );
    let (reply, _) = until_reply(&app, 3);
    assert_eq!(reply["result"]["id"], "project");
    app.request(
        4,
        json!({"type": "projectWorkspaces.list", "projectId": "project"}),
    );
    assert_eq!(app.receive()["result"][0]["id"], "workspace");
    app.request(
        5,
        json!({"type": "threads.create", "projectPath": path, "sourceId": source,
        "workspaceId": "workspace", "clientDraftId": "draft:1"}),
    );
    let (created, events) = until_reply(&app, 5);
    assert_eq!(created["ok"], true, "{created}");
    let event = events
        .iter()
        .find(|event| event["type"] == "thread.created")
        .unwrap();
    assert_eq!(event["clientDraftId"], "draft:1");
    let thread = created["result"]["thread"]["id"].as_str().unwrap();
    app.request(
        6,
        json!({"type": "threads.updateComposerSettings", "threadId": thread,
        "model": "fixture", "reasoningEffort": "medium"}),
    );
    assert_eq!(app.receive()["ok"], true);

    app.request(
        7,
        json!({"type": "turn.start", "threadId": thread, "sourceId": source,
        "projectPath": path, "text": "Bonjour"}),
    );
    let mut streamed = false;
    let approval_id = loop {
        let frame = app.receive();
        let event = &frame["notice"]["event"];
        assert_ne!(
            frame["id"], 7,
            "turn must wait for the fixture approval: {frame}"
        );
        if event["type"] == "message.delta" {
            assert_eq!(event["delta"], "Bonjour depuis Codex");
            assert_eq!(event["sourceId"], source);
            streamed = true;
        }
        if event["type"] == "approval.requested" {
            assert_eq!(event["approval"]["threadId"], thread);
            break event["approval"]["id"].as_str().unwrap().to_owned();
        }
    };
    assert!(streamed);
    app.request(
        8,
        json!({"type": "sourceInstances.stop", "sourceId": source, "force": false}),
    );
    let (busy, _) = until_reply(&app, 8);
    assert_eq!(busy["ok"], false);

    app.request(
        13,
        json!({"type": "turn.start", "threadId": thread, "sourceId": source,
        "projectPath": path, "text": "A second turn must wait"}),
    );
    let (duplicate, _) = until_reply(&app, 13);
    assert_eq!(duplicate["ok"], false);

    app.request(
        9,
        json!({"type": "approval.respond", "approvalId": approval_id, "decision": "decline"}),
    );
    let mut expected = [false; 3];
    for _ in 0..15 {
        let frame = app.receive();
        if frame["id"] == 7 {
            assert_eq!(frame["result"]["turnId"], "turn-1");
            expected[0] = true;
        }
        if frame["id"] == 9 {
            assert_eq!(frame["ok"], true);
            expected[1] = true;
        }
        if frame["notice"]["event"]["type"] == "turn.completed" {
            expected[2] = true;
        }
        if expected.iter().all(|seen| *seen) {
            break;
        }
    }
    assert_eq!(expected, [true; 3]);

    app.request(
        10,
        json!({"type": "threads.open", "threadId": thread, "sourceId": source}),
    );
    let (opened, _) = until_reply(&app, 10);
    assert_eq!(
        opened["result"]["turns"][0]["items"][1]["content"],
        "Bonjour depuis Codex"
    );
    assert_eq!(
        opened["result"]["turns"][0]["workspaceContext"]["workspaceId"],
        "workspace"
    );
    let database =
        Connection::open(profile.0.join("opencodex-cache/opencodex-cache.sqlite")).unwrap();
    let outstanding: i64 = database
        .query_row(
            "SELECT count(*) FROM workspace_execution_reservations",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(outstanding, 0);
    app.request(
        11,
        json!({"type": "sourceInstances.restart", "sourceId": source, "force": false}),
    );
    let (restarted, _) = until_reply(&app, 11);
    assert_eq!(restarted["result"]["phase"], "ready");
    app.request(
        12,
        json!({"type": "approval.respond", "approvalId": approval_id, "decision": "decline"}),
    );
    assert_eq!(app.receive()["ok"], false);
    app.expect_clean_shutdown();
}

#[test]
fn test_desktop_should_refuse_workspace_paths_and_source_hints_that_conflict_with_storage() {
    let profile = TemporaryProfile::new();
    let (source, path) = prepare_profile(&profile.0);
    let mut app = Application::spawn_with_startup(&profile.0, &[], true);
    assert_eq!(app.receive()["ok"], true);
    app.request(
        2,
        json!({"type": "threads.create", "projectPath": path, "sourceId": source,
        "workspaceId": "other-workspace"}),
    );
    let (refused, _) = until_reply(&app, 2);
    assert_eq!(refused["ok"], false);
    assert!(
        refused["message"]
            .as_str()
            .unwrap()
            .contains("primary project workspace")
    );
    app.request(
        3,
        json!({"type": "threads.create", "projectPath": path, "sourceId": source,
        "workspaceId": "workspace"}),
    );
    let (created, _) = until_reply(&app, 3);
    let thread = created["result"]["thread"]["id"].as_str().unwrap();
    app.request(
        4,
        json!({"type": "turn.start", "threadId": thread, "projectPath": path,
        "sourceId": "other-source", "text": "refuse me"}),
    );
    assert_eq!(
        app.receive()["message"],
        "Thread source conflicts with its persisted association."
    );
    app.expect_clean_shutdown();
}

/// Builds a profile using the actual schema and an isolated synthetic Codex engine.
fn prepare_profile(profile: &Path) -> (String, String) {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/application/native-chat.mjs");
    let node = Command::new("node")
        .args(["-p", "process.execPath"])
        .output()
        .unwrap();
    assert!(node.status.success());
    let node = std::str::from_utf8(&node.stdout).unwrap().trim();
    fs::write(
        profile.join("settings.json"),
        json!({"codexCommand": format!("\"{node}\" \"{}\"", fixture.display())}).to_string(),
    )
    .unwrap();
    let mut app = Application::spawn(profile, &[]);
    let source = app.receive()["result"]["defaultSourceId"]
        .as_str()
        .unwrap()
        .to_owned();
    app.expect_clean_shutdown();
    let project = profile.join("project");
    fs::create_dir(&project).unwrap();
    let path = project.to_str().unwrap().to_owned();
    let database =
        Connection::open(profile.join("opencodex-cache/opencodex-cache.sqlite")).unwrap();
    database
        .execute(
            "INSERT INTO projects (id, source_id, source_key, path, kind, default_name,
        created_at, updated_at, last_seen_at) VALUES ('project', ?1, ?1, ?2, 'project', 'Fixture',
        '2025-01-01', '2025-01-01', '2025-01-01')",
            params![source, path],
        )
        .unwrap();
    database.execute("INSERT INTO project_workspaces (id, project_id, source_id, source_key, path, is_primary)
        VALUES ('workspace', 'project', ?1, ?1, ?2, 1)", params![source, path]).unwrap();
    (source, path)
}

/// Collects application notices while waiting for one correlated response.
fn until_reply(app: &Application, id: u64) -> (Value, Vec<Value>) {
    let mut events = Vec::new();
    loop {
        let mut frame = app.receive();
        if frame["id"] == id {
            return (frame, events);
        }
        if frame["notice"]["event"].is_object() {
            events.push(frame["notice"]["event"].take());
        }
    }
}
