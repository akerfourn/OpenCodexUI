use std::ffi::OsStr;
use std::fs;
use std::path::Path;
use std::process::Command;

#[path = "support/application.rs"]
mod application;
use application::{Application, TemporaryProfile};

use rusqlite::{Connection, TransactionBehavior};
use serde_json::{Value, json};

/// Uses the synthetic compatibility process for requests still delegated to Node.
fn start_with_worker(directory: &Path) -> Application {
    let worker = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/application/backend-worker.mjs");
    Application::spawn(directory, &[OsStr::new("node"), worker.as_os_str()])
}

#[test]
fn test_desktop_should_reap_a_managed_source_and_reject_stale_writes_after_restart() {
    let profile = TemporaryProfile::new();
    let mut app = start_with_worker(&profile.0);
    assert_eq!(app.receive()["ok"], true);
    let node = node_executable();
    let launch = |handle| source_launch(&node, handle, "process.stdin.pipe(process.stdout)");

    app.call(2, "codex.worker.open", launch("external"));
    assert_eq!(
        app.receive()["ok"],
        false,
        "only the private worker may launch processes"
    );
    process_call(&mut app, 3, "open", launch("first"));
    assert_eq!(app.receive()["ok"], true);
    process_call(&mut app, 4, "open", launch("overlap"));
    assert_eq!(
        app.receive()["message"],
        "The Codex source already has a session."
    );
    process_call(
        &mut app,
        5,
        "close",
        json!({ "sourceId": "local", "handle": "first" }),
    );
    assert_eq!(app.receive()["ok"], true);
    process_call(&mut app, 6, "open", launch("second"));
    assert_eq!(app.receive()["ok"], true);
    process_call(
        &mut app,
        7,
        "send",
        json!({ "sourceId": "local", "handle": "first", "frame": {} }),
    );
    assert_eq!(app.receive()["ok"], false);
    process_call(
        &mut app,
        8,
        "close",
        json!({ "sourceId": "local", "handle": "first" }),
    );
    assert_eq!(app.receive()["ok"], true);
    process_call(
        &mut app,
        9,
        "send",
        json!({ "sourceId": "local", "handle": "second", "frame": {"id": 9} }),
    );
    let frames = [app.receive(), app.receive()];
    let received = frames.iter().find(|frame| frame["id"] == 9).unwrap();
    assert_eq!(received["ok"], true);
    let notice = frames.iter().find_map(|frame| frame.get("notice")).unwrap();
    assert_eq!(notice["handle"], "second");
    assert_eq!(notice["event"], "stdout");
    assert_eq!(
        serde_json::from_str::<Value>(notice["text"].as_str().unwrap()).unwrap(),
        json!({"id": 9})
    );
    app.expect_clean_shutdown();
}

#[test]
fn test_desktop_should_service_settings_when_a_source_is_not_reading_its_input() {
    let profile = TemporaryProfile::new();
    let mut app = start_with_worker(&profile.0);
    assert_eq!(app.receive()["ok"], true);
    let launch = source_launch(&node_executable(), "blocked", "setTimeout(() => {}, 10000)");
    process_call(&mut app, 2, "open", launch);
    assert_eq!(app.receive()["ok"], true);
    process_call(
        &mut app,
        3,
        "send",
        json!({ "sourceId": "local", "handle": "blocked", "frame": { "text": "a".repeat(2 * 1024 * 1024) } }),
    );
    app.request(
        4,
        json!({ "type": "settings.update", "patch": { "theme": "dark" } }),
    );
    let settings = app.receive();
    assert_eq!(
        settings["id"], 4,
        "settings should complete before the blocked write"
    );
    assert_eq!(settings["ok"], true);

    process_call(
        &mut app,
        5,
        "close",
        json!({ "sourceId": "local", "handle": "blocked" }),
    );
    let frames = [app.receive(), app.receive()];
    assert_eq!(
        frames.iter().find(|frame| frame["id"] == 3).unwrap()["ok"],
        false
    );
    assert_eq!(
        frames.iter().find(|frame| frame["id"] == 5).unwrap()["ok"],
        true
    );
    app.expect_clean_shutdown();
}

/// Finds the native Node executable even when Windows resolves `node` via a shim.
fn node_executable() -> String {
    let node = Command::new("node")
        .args(["-p", "process.execPath"])
        .output()
        .unwrap();
    assert!(node.status.success());
    std::str::from_utf8(&node.stdout).unwrap().trim().to_owned()
}

/// Describes one controlled child for a local desktop source.
fn source_launch(node: &str, handle: &str, script: &str) -> Value {
    json!({ "sourceId": "local", "handle": handle, "command": node, "args": ["-e", script] })
}

/// Issues a request from the synthetic worker over the private daemon pipe.
fn process_call(app: &mut Application, id: u64, method: &str, params: Value) {
    app.request(id, json!({ "type": "fixture.process", "method": format!("codex.worker.{method}"), "params": params }));
}

#[test]
fn test_desktop_should_return_persisted_sources_and_project_counts_to_the_worker() {
    let profile = TemporaryProfile::new();
    let mut app = start_with_worker(&profile.0);
    assert_eq!(app.receive()["ok"], true);
    let database =
        Connection::open(profile.0.join("opencodex-cache/opencodex-cache.sqlite")).unwrap();
    database.execute_batch(
        "UPDATE sources SET last_detected_codex_version = '0.100.0', last_detection_error = 'old';
         INSERT INTO projects (id, source_id, source_key, path, kind, default_name, created_at, updated_at, last_seen_at)
         SELECT 'project', id, id, '/project', 'project', 'Test', '2026-01-01', '2026-01-01', '2026-01-01' FROM sources;
         INSERT INTO projects (id, source_id, source_key, path, kind, default_name, created_at, updated_at, last_seen_at)
         SELECT 'discussion', id, id, '/discussion', 'discussion', 'Test', '2026-01-01', '2026-01-01', '2026-01-01' FROM sources;",
    ).unwrap();
    app.request(2, json!({ "type": "sources.list" }));
    let reply = app.receive();
    assert_eq!(reply["id"], 2);
    assert_eq!(reply["ok"], true);
    assert_eq!(reply["result"].as_array().unwrap().len(), 1);
    assert_eq!(reply["result"][0]["associatedProjectCount"], 1);
    assert_eq!(
        reply["result"][0]["source"]["last_detected_codex_version"],
        "0.100.0"
    );
    assert_eq!(reply["result"][0]["source"]["last_detection_error"], "old");
    app.expect_clean_shutdown();
}

#[test]
fn test_desktop_should_publish_the_same_native_catalogue_at_bootstrap_and_refresh() {
    let profile = TemporaryProfile::new();
    let mut app = start_with_worker(&profile.0);
    assert_eq!(app.receive()["ok"], true);
    let database =
        Connection::open(profile.0.join("opencodex-cache/opencodex-cache.sqlite")).unwrap();
    database.execute_batch(
        "INSERT INTO projects (id, source_id, source_key, path, default_name, created_at, updated_at, last_seen_at)
         SELECT 'active', id, id, '/project', 'Active', '2026-01-02', '2026-01-02', '2026-01-02' FROM sources;
         INSERT INTO projects (id, path, default_name, created_at, updated_at, last_seen_at) VALUES
          ('duplicate', '/project', 'Duplicate', '2026-01-01', '2026-01-01', '2026-01-01'),
          ('orphan', '/orphan', 'Orphan', '2026-01-01', '2026-01-01', '2026-01-01');
         INSERT INTO project_tree_items (item_type, project_id, sort_order) VALUES ('project', 'active', 0);",
    ).unwrap();
    database.execute("UPDATE projects SET preferences_json = ?1 WHERE id = 'active'", [json!({
        "git": { "syncStrategy": "merge", "commitProtectedBranches": ["main", " main", "dev"] },
        "context": { "folders": [{ "id": " context ", "path": " /fixture ", "envFilePermission": "write" }] },
        "workspaceRetention": { "days": 0 },
    }).to_string()]).unwrap();

    app.request(2, json!({ "type": "app.bootstrap" }));
    assert_eq!(app.receive()["notice"]["event"]["type"], "app.bootstrap");
    let catalog = app.receive();
    let event = &catalog["notice"]["event"];
    assert_eq!(event["type"], "projects.updated");
    let projects = &event["projects"];
    assert_eq!(projects[0]["id"], "active");
    assert_eq!(projects[1]["id"], "orphan");
    assert_eq!(projects[1]["sourceId"], Value::Null);
    assert_eq!(projects.as_array().unwrap().len(), 2);
    assert_eq!(
        projects[0]["preferences"],
        json!({
            "git": { "syncStrategy": "merge", "commitProtectedBranches": ["dev", "main"] },
            "context": { "permissionsProfileId": "opencodex-context", "lastSyncedAt": null, "folders": [{
                "id": "context", "path": "/fixture", "label": null, "enabled": true,
                "permission": "read", "envFilePermission": "deny"
            }] },
            "workspaceRetention": { "days": null }
        })
    );
    let groups = app.receive();
    assert_eq!(groups["notice"]["event"]["type"], "projectGroups.updated");
    assert_eq!(
        groups["notice"]["event"]["snapshot"]["items"][0]["projectId"],
        "active"
    );
    assert_eq!(app.receive()["id"], 2);
    app.request(3, json!({ "type": "projects.list" }));
    assert_eq!(app.receive(), catalog);
    assert_eq!(app.receive()["result"], *projects);
    app.expect_clean_shutdown();
}

#[test]
fn test_application_should_store_preferences_through_rust_in_an_existing_profile() {
    let profile = TemporaryProfile::new();
    let legacy_directory = profile.0.join("cache");
    fs::create_dir(&legacy_directory).unwrap();
    fs::write(legacy_directory.join("opencodex-cache.sqlite"), []).unwrap();
    let settings = profile.0.join("settings.json");
    fs::write(
        &settings,
        br#"{"language":"fr","onboardingCompleted":true}"#,
    )
    .unwrap();
    let mut app = start_with_worker(&profile.0);
    let opened = app.receive();
    assert_eq!(opened["result"]["language"], "fr");
    assert_eq!(opened["result"]["onboardingCompleted"], true);
    assert_eq!(opened["result"]["codexCommand"], "codex");

    app.request(
        8,
        json!({ "type": "projectTasks.list", "projectId": "project" }),
    );
    assert_eq!(app.receive()["result"], json!([]));

    app.request(2, json!({ "type": "settings.update", "patch": { "language": "en", "onboardingCompleted": true } }));
    assert_eq!(app.receive()["result"], json!({ "saved": true }));
    let saved: Value = serde_json::from_slice(&fs::read(settings).unwrap()).unwrap();
    assert_eq!(
        saved,
        json!({ "language": "en", "onboardingCompleted": true })
    );

    app.request(
        3,
        json!({ "type": "emojiCatalog.update", "overrides": {
        "schemaVersion": 1, "overrides": { "🦀": { "addedAliases": [" rust ", "rust"] } }
    } }),
    );
    let normalized = json!({ "schemaVersion": 1, "overrides": {
        "🦀": { "addedAliases": ["rust"], "removedDefaultAliases": [] }
    } });
    assert_eq!(app.receive()["result"], normalized);
    app.request(4, json!({ "type": "emojiCatalog.get" }));
    assert_eq!(app.receive()["result"], normalized);
    app.request(5, json!({ "type": "settings.get" }));
    assert_eq!(app.receive()["result"], saved);
    app.request(
        6,
        json!({ "type": "projectTasks.list", "projectId": "project" }),
    );
    assert_eq!(app.receive()["result"], json!([]));
    app.request(
        7,
        json!({ "type": "projectTasks.delete", "taskId": "task" }),
    );
    assert_eq!(
        app.receive()["notice"]["event"]["requestType"],
        "projectTasks.delete"
    );
    assert_eq!(
        app.receive()["message"],
        "Project tasks require the local cache."
    );
    app.expect_clean_shutdown();
    assert!(!profile.0.join("opencodex-cache").exists());
}

#[test]
fn test_application_should_manage_tasks_in_the_existing_sqlite_schema() {
    let profile = TemporaryProfile::new();
    let database = create_existing_tasks(&profile.0);
    let mut app = start_with_worker(&profile.0);
    assert_eq!(app.receive()["ok"], true);

    app.request(2, json!({ "type": "projectTasks.create", "projectId": " project ",
        "title": "\u{feff} Finish Rust port ", "description": " details ", "status": "inProgress"
    }));
    let created = app.receive()["result"].clone();
    let task_id = created["id"].as_str().unwrap();
    assert_eq!(created["projectId"], "project");
    assert_eq!(created["title"], "Finish Rust port");
    assert_eq!(created["description"], "details");
    assert_eq!(created["createdAt"], created["updatedAt"]);
    assert_eq!(created["createdAt"].as_str().unwrap().len(), 24);

    app.request(
        3,
        json!({ "type": "projectTasks.list", "projectId": "project" }),
    );
    let tasks = app.receive()["result"].clone();
    assert_eq!(tasks[0], created);
    assert_eq!(tasks[1]["id"], "task");

    app.request(
        4,
        json!({ "type": "projectTasks.update", "taskId": task_id,
            "patch": { "description": "  ", "status": "toValidate" }
        }),
    );
    let updated = app.receive()["result"].clone();
    assert_eq!(updated["createdAt"], created["createdAt"]);
    assert_eq!(updated["description"], "");
    assert_eq!(updated["status"], "toValidate");

    app.request(
        5,
        json!({ "type": "projectTasks.create", "projectId": "missing",
            "title": "Orphan task", "description": "", "status": "todo"
        }),
    );
    assert_eq!(
        app.receive()["notice"]["event"]["requestType"],
        "projectTasks.create"
    );
    let denied = app.receive();
    assert_eq!(denied["ok"], false);
    assert!(denied["message"].as_str().unwrap().contains("FOREIGN KEY"));

    app.request(
        6,
        json!({ "type": "projectTasks.delete", "taskId": task_id }),
    );
    assert_eq!(app.receive()["result"], json!({ "ok": true }));
    let count: i64 = database
        .query_row("SELECT COUNT(*) FROM project_tasks", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 1);
    app.expect_clean_shutdown();
}

#[test]
fn test_application_should_preserve_a_concurrent_task_edit_without_blocking_the_protocol() {
    let profile = TemporaryProfile::new();
    let mut database = create_existing_tasks(&profile.0);
    let mut app = start_with_worker(&profile.0);
    assert_eq!(app.receive()["ok"], true);

    let legacy_write = database
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .unwrap();
    legacy_write
        .execute(
            "UPDATE project_tasks SET description = ?1 WHERE id = 'task'",
            ["Saved in the other instance"],
        )
        .unwrap();
    app.request(
        2,
        json!({ "type": "projectTasks.update", "taskId": "task",
            "patch": { "title": "Saved in the daemon", "description": null }
        }),
    );
    app.request(3, json!({ "type": "settings.get" }));
    let settings_reply = app.receive();
    assert_eq!(
        settings_reply["id"], 3,
        "settings should answer while SQLite is locked"
    );
    assert_eq!(settings_reply["ok"], true);
    legacy_write.commit().unwrap();

    let updated = app.receive();
    assert_eq!(updated["id"], 2);
    assert_eq!(updated["result"]["title"], "Saved in the daemon");
    assert_eq!(
        updated["result"]["description"],
        "Saved in the other instance"
    );
    app.expect_clean_shutdown();
}

/// Seeds a project and task in the versioned schema used by existing profiles.
fn create_existing_tasks(profile: &Path) -> Connection {
    let directory = profile.join("opencodex-cache");
    fs::create_dir(&directory).unwrap();
    let database = Connection::open(directory.join("opencodex-cache.sqlite")).unwrap();
    let schema = include_str!("../../../packages/opencodex-cache/schema/current.sql");
    database.pragma_update(None, "journal_mode", "WAL").unwrap();
    database.pragma_update(None, "foreign_keys", "ON").unwrap();
    database.execute_batch(schema).unwrap();
    database
        .execute_batch(
            "INSERT INTO projects (id, path, default_name, created_at, updated_at, last_seen_at)
         VALUES ('project', '/fixture', 'Fixture', '2026-01-01', '2026-01-01', '2026-01-01');
         INSERT INTO project_tasks VALUES
             ('task', 'project', 'Existing task', '', 'todo',
              '2026-11-01T00:00:00.000Z', '2026-11-01T00:00:00.000Z');",
        )
        .unwrap();
    database
}

#[test]
fn test_application_should_forward_native_callbacks_and_events_with_overlapping_ids() {
    let profile = TemporaryProfile::new();
    let mut app = start_with_worker(&profile.0);
    assert!(app.receive()["ok"].as_bool().unwrap());

    app.request(
        2,
        json!({ "type": "projects.pickDirectory", "mode": "open" }),
    );
    assert_eq!(
        app.receive()["notice"]["event"]["type"],
        "connection.status"
    );
    let callback = app.receive();
    assert_eq!(callback["method"], "host.request");
    assert_eq!(callback["id"], 2);

    app.request(3, json!({ "type": "attachments.pickImages" }));
    let files = app.receive();
    assert_eq!(files["method"], "host.request");
    assert_eq!(files["params"]["type"], "pickAttachmentFiles");
    assert_ne!(files["id"], callback["id"]);
    let image = json!({ "kind": "image", "path": "fixture.png" });
    app.send(json!({ "kind": "response", "id": files["id"], "ok": true,
        "result": [image, { "kind": "file", "path": "fixture.txt" }]
    }));
    assert_eq!(
        app.receive(),
        json!({ "kind": "response", "id": 3, "ok": true, "result": [image] })
    );

    app.send(json!({ "kind": "response", "id": 2, "ok": true, "result": null }));
    assert_eq!(
        app.receive(),
        json!({ "kind": "response", "id": 2, "ok": true, "result": null })
    );
    app.expect_clean_shutdown();
}
