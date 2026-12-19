use std::ffi::OsStr;
use std::fs;
use std::path::Path;
use std::process::Command;

use rusqlite::Connection;
use serde_json::{Value, json};

#[path = "support/application.rs"]
mod application;
use application::{Application, TemporaryProfile};

#[test]
fn test_rust_backend_should_reject_unknown_requests_by_name() {
    let profile = TemporaryProfile::new();
    let mut app = Application::spawn_with_startup(&profile.0, &[], true);
    assert_eq!(app.receive()["ok"], true);

    app.request(2, json!({"type":"fixture.unimplemented"}));
    let failure = app.receive();
    assert_eq!(failure["id"], 2);
    assert_eq!(failure["ok"], false);
    assert_eq!(
        failure["message"],
        "Unsupported Rust backend request \"fixture.unimplemented\"."
    );

    app.request(3, json!({"type":"projectTasks.list","projectId":"fixture"}));
    assert_eq!(app.receive()["result"], json!([]));
    app.expect_clean_shutdown();
}

#[test]
fn test_rust_backend_should_reject_startup_with_a_worker_configured() {
    let profile = TemporaryProfile::new();
    let unavailable = profile.0.join("missing-runtime");
    let app = Application::spawn_with_startup(
        &profile.0,
        &[unavailable.as_os_str(), OsStr::new("backend.cjs")],
        true,
    );
    let failure = app.receive();
    assert_eq!(failure["id"], 1);
    assert_eq!(failure["ok"], false);
    assert_eq!(
        failure["message"],
        "Rust backend startup rejects compatibility worker arguments."
    );
    assert!(!profile.0.join("opencodex-cache").exists());
}

#[test]
fn test_application_should_open_current_data_before_starting_a_configured_worker() {
    let profile = TemporaryProfile::new();
    let unavailable = profile.0.join("missing-runtime");
    let mut app = Application::spawn(
        &profile.0,
        &[unavailable.as_os_str(), OsStr::new("backend.cjs")],
    );
    let opening = app.receive();
    assert_eq!(opening["ok"], true);
    assert_eq!(opening["result"]["onboardingCompleted"], false);
    app.call(2, "renderer.reset", Value::Null);
    assert_eq!(app.receive()["ok"], true);
    app.request(
        3,
        json!({ "type": "projectTasks.list", "projectId": "project" }),
    );
    assert_eq!(app.receive()["result"], json!([]));

    app.request(
        4,
        json!({ "type": "settings.update", "patch": { "language": "fr" } }),
    );
    let changed = app.receive()["result"].clone();
    assert_eq!(changed["language"], "fr");

    app.request(5, json!({ "type": "app.bootstrap" }));
    let fallback = app.receive();
    assert_eq!(fallback["id"], 5);
    assert_eq!(fallback["ok"], false);
    assert!(
        fallback["message"]
            .as_str()
            .unwrap()
            .contains("Unable to start the backend worker")
    );

    app.request(6, json!({ "type": "settings.get" }));
    assert_eq!(app.receive()["result"], changed);
    app.expect_clean_shutdown();
}

#[test]
fn test_application_should_initialize_and_reopen_shared_catalogues_in_native_mode() {
    let profile = TemporaryProfile::new();
    let mut first = Application::spawn(&profile.0, &[]);
    let mut second = Application::spawn(&profile.0, &[]);
    assert_eq!(first.receive()["ok"], true);
    assert_eq!(second.receive()["ok"], true);

    first.request(2, json!({ "type": "app.bootstrap" }));
    let bootstrap = first.receive();
    assert_eq!(bootstrap["notice"]["event"]["type"], "app.bootstrap");
    let sources = &bootstrap["notice"]["event"]["sources"];
    let source = &sources[0];
    let source_id = source["id"].as_str().unwrap();
    assert_eq!(source["kind"], "local");
    assert_eq!(first.receive()["notice"]["event"]["projects"], json!([]));
    assert_eq!(first.receive()["result"], json!({ "ok": true }));

    let database =
        Connection::open(profile.0.join("opencodex-cache/opencodex-cache.sqlite")).unwrap();
    database.execute(
        "INSERT INTO projects (id, source_id, source_key, path, default_name, created_at, updated_at, last_seen_at)
         VALUES ('project', ?1, ?1, '/fixture', 'Fixture', '2026-01-01', '2026-01-01', '2026-01-01')",
        [source_id],
    ).unwrap();
    second.request(2, json!({ "type": "sources.list" }));
    let current_sources = second.receive();
    assert_eq!(current_sources["result"].as_array().unwrap().len(), 1);
    assert_eq!(current_sources["result"][0]["id"], source_id);
    assert_eq!(current_sources["result"][0]["associatedProjectCount"], 1);

    second.request(3, json!({ "type": "projects.list" }));
    let projects = second.receive()["notice"]["event"]["projects"].clone();
    assert_eq!(projects[0]["id"], "project");
    assert_eq!(projects[0]["sourceId"], source_id);
    assert_eq!(second.receive()["result"], projects);
    second.request(
        4,
        json!({ "type": "projectTasks.create", "projectId": "project",
        "title": "Standalone task", "description": "", "status": "todo" }),
    );
    assert_eq!(second.receive()["result"]["title"], "Standalone task");
    first.expect_clean_shutdown();
    second.expect_clean_shutdown();
}

#[test]
fn test_application_should_preserve_older_sqlite_data_until_the_compatibility_upgrade() {
    let profile = TemporaryProfile::new();
    let directory = profile.0.join("opencodex-cache");
    fs::create_dir(&directory).unwrap();
    let path = directory.join("opencodex-cache.sqlite");
    {
        let database = Connection::open(&path).unwrap();
        database.execute_batch(
            "CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY, applied_at TEXT NOT NULL);
             INSERT INTO schema_migrations VALUES (55, '2026-01-01');
             CREATE TABLE preserved (value TEXT);
             INSERT INTO preserved VALUES ('previous work');",
        ).unwrap();
    }

    let before = fs::read(&path).unwrap();
    let mut app = Application::spawn(&profile.0, &[]);
    assert_eq!(app.receive()["ok"], true);
    app.request(2, json!({ "type": "projects.list" }));
    let response = app.receive();
    assert_eq!(response["ok"], false);
    assert!(
        response["message"]
            .as_str()
            .unwrap()
            .contains("must be prepared")
    );
    app.expect_clean_shutdown();
    assert_eq!(fs::read(path).unwrap(), before);
}

#[test]
fn test_native_startup_should_create_default_workspace_storage_once() {
    let profile = TemporaryProfile::new();
    let mut first = Application::spawn_with_startup(&profile.0, &[], true);
    let mut second = Application::spawn_with_startup(&profile.0, &[], true);
    let opened = first.receive();
    let duplicate = second.receive();
    assert_eq!(opened["ok"], true, "{opened}");
    assert_eq!(
        duplicate["result"]["workspaceRoots"],
        opened["result"]["workspaceRoots"]
    );
    assert_eq!(opened["result"]["defaultWorkspaceRootInitialized"], true);
    assert_eq!(
        opened["result"]["workspaceRoots"],
        json!([{
            "id":"app-data","sourceId":opened["result"]["defaultSourceId"],
            "label":"OpenCodexUI","path":profile.0.join("workspaces"),"isDefault":true
        }])
    );
    assert!(profile.0.join("workspaces").is_dir());
    second.request(
        2,
        json!({"type":"settings.update","patch":{"workspaceRoots":[]}}),
    );
    let removed = second.receive();
    assert_eq!(removed["ok"], true, "{removed}");
    assert_eq!(removed["result"]["workspaceRoots"], json!([]));
    first.expect_clean_shutdown();
    second.expect_clean_shutdown();

    let mut reopened = Application::spawn_with_startup(&profile.0, &[], true);
    let opened = reopened.receive();
    assert_eq!(opened["result"]["workspaceRoots"], json!([]));
    assert_eq!(opened["result"]["defaultWorkspaceRootInitialized"], true);
    reopened.expect_clean_shutdown();
}

#[test]
fn test_native_settings_should_reject_ambiguous_defaults_and_normalize_source_paths() {
    let profile = TemporaryProfile::new();
    let mut app = Application::spawn_with_startup(&profile.0, &[], true);
    let opened = app.receive();
    let source = &opened["result"]["defaultSourceId"];
    let root = json!({"id":"local","sourceId":source,"label":" Windows storage ",
        "path":r"D:/projects/../worktrees","isDefault":true});
    let remote = json!({"id":"remote","sourceId":"ssh-fixture","label":"POSIX storage",
        "path":"/srv/./repos/../worktrees","isDefault":true});
    app.request(
        2,
        json!({"type":"settings.update", "patch":{"workspaceRoots":[root,remote]}}),
    );
    let updated = app.receive();
    assert_eq!(updated["ok"], true, "{updated}");
    assert_eq!(
        updated["result"]["workspaceRoots"][0]["path"],
        r"D:\worktrees"
    );
    assert_eq!(
        updated["result"]["workspaceRoots"][0]["label"],
        "Windows storage"
    );
    assert_eq!(
        updated["result"]["workspaceRoots"][1]["path"],
        "/srv/worktrees"
    );
    let duplicate = json!({"id":"extra","sourceId":source,"label":"Second",
        "path":r"E:\other","isDefault":true});
    app.request(
        3,
        json!({"type":"settings.update", "patch":{"workspaceRoots":[root,duplicate]}}),
    );
    let rejected = app.receive();
    assert_eq!(rejected["ok"], false, "{rejected}");
    assert!(
        rejected["message"]
            .as_str()
            .unwrap()
            .contains("exactly one default")
    );
    app.request(4, json!({"type":"settings.get"}));
    assert_eq!(
        app.receive()["result"]["workspaceRoots"],
        updated["result"]["workspaceRoots"]
    );
    app.expect_clean_shutdown();
}

#[cfg(windows)]
#[test]
fn test_application_should_create_and_read_a_profile_beyond_the_win32_path_limit() {
    let profile = TemporaryProfile::new();
    let nested = profile.0.join("long-profile".repeat(12));
    let mut app = Application::spawn(&nested, &[]);
    let opened = app.receive();
    assert_eq!(opened["ok"], true);
    assert!(opened["result"]["defaultSourceId"].is_string());
    app.request(
        2,
        json!({ "type": "projectTasks.list", "projectId": "project" }),
    );
    assert_eq!(app.receive()["result"], json!([]));
    app.expect_clean_shutdown();
}

#[test]
fn test_application_should_stream_and_close_a_profile_source_without_a_worker() {
    let profile = TemporaryProfile::new();
    // Node is only the synthetic Codex executable here. It is not the application backend.
    let node = Command::new("node")
        .args(["-p", "process.execPath"])
        .output()
        .unwrap();
    assert!(node.status.success());
    let node = std::str::from_utf8(&node.stdout).unwrap().trim();
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/codex-rpc/app-server.mjs");
    fs::write(
        profile.0.join("settings.json"),
        json!({ "codexCommand": format!("\"{node}\" \"{}\" application", fixture.display()) })
            .to_string(),
    )
    .unwrap();

    let mut app = Application::spawn(&profile.0, &[]);
    assert_eq!(app.receive()["ok"], true);
    app.call(2, "codex.session.open", json!({ "sourceId": "missing" }));
    assert_eq!(app.receive()["ok"], false);
    app.call(3, "codex.session.open", json!({ "sourceId": null }));
    let opened = app.receive();
    let id = opened["result"]["sourceId"].as_str().unwrap();
    let ready = app.receive()["notice"].clone();
    assert_eq!(ready["sourceId"], id);
    assert_eq!(ready["frame"]["id"], opened["result"]["openRequestId"]);
    assert_eq!(ready["frame"]["result"]["status"], "ready");

    send_codex(
        &mut app,
        4,
        id,
        json!({
            "jsonrpc": "2.0", "id": "thread", "method": "opencodex/thread/start",
            "params": { "workingDirectory": profile.0, "approvalPolicy": "on-request" },
        }),
    );
    let created = app.receive();
    assert_eq!(created["notice"]["frame"]["id"], "thread");
    let thread_id = created["notice"]["frame"]["result"]["thread"]["id"]
        .as_str()
        .unwrap();
    send_codex(
        &mut app,
        5,
        id,
        json!({
            "jsonrpc": "2.0", "id": "turn", "method": "opencodex/turn/start",
            "params": { "threadId": thread_id, "input": [{ "type": "text", "text": "Bonjour" }] },
        }),
    );
    assert_eq!(
        app.receive()["notice"]["frame"]["params"]["kind"],
        "turn.started"
    );
    assert_eq!(
        app.receive()["notice"]["frame"]["params"]["payload"]["delta"],
        "Bonjour"
    );
    let approval = app.receive()["notice"]["frame"].clone();
    assert_eq!(approval["method"], "opencodex/approvals/requested");
    app.call(6, "activity", Value::Null);
    assert_eq!(app.receive()["result"]["hasActiveTurns"], true);
    send_codex(
        &mut app,
        7,
        id,
        json!({
            "jsonrpc": "2.0", "id": approval["id"], "result": { "opencodexDecision": "decline" },
        }),
    );
    assert_eq!(
        app.receive()["notice"]["frame"]["result"]["turn"]["id"],
        "turn-1"
    );
    assert_eq!(
        app.receive()["notice"]["frame"]["params"]["kind"],
        "turn.completed"
    );
    app.call(8, "activity", Value::Null);
    assert_eq!(app.receive()["result"]["hasActiveTurns"], false);
    app.call(9, "codex.session.close", json!({ "sourceId": id }));
    assert_eq!(app.receive()["ok"], true);
    app.call(10, "codex.session.open", json!({ "sourceId": id }));
    assert_eq!(app.receive()["result"]["sourceId"], id);
    assert_eq!(
        app.receive()["notice"]["frame"]["result"]["status"],
        "ready"
    );
    app.expect_clean_shutdown();
}

/// Sends one engine frame and verifies its application-level acknowledgement.
fn send_codex(app: &mut Application, request_id: u64, source_id: &str, frame: Value) {
    app.call(
        request_id,
        "codex.session.send",
        json!({ "sourceId": source_id, "frame": frame }),
    );
    let acknowledgement = app.receive();
    assert_eq!(acknowledgement["id"], request_id);
    assert_eq!(acknowledgement["ok"], true);
}
