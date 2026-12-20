use std::fs;
use std::thread;
use std::time::{Duration, Instant};

use rusqlite::Connection;
use serde_json::{Value, json};

use super::{Application, TemporaryProfile, checked, git, init_git, prepare_profile, rejected};

#[test]
fn test_custom_source_worktree_should_complete_maintenance_with_host_access() {
    let profile = TemporaryProfile::new();
    prepare_profile(&profile.0);
    let checkout = profile.0.join("shared");
    fs::create_dir(&checkout).unwrap();
    init_git(&checkout);
    let settings: Value =
        serde_json::from_slice(&fs::read(profile.0.join("settings.json")).unwrap()).unwrap();
    let mut app = Application::spawn_with_startup(&profile.0, &[], true);
    assert_eq!(app.receive()["ok"], true);
    let source = checked(
        &mut app,
        2,
        json!({"type":"sources.create","kind":"custom","name":"Shared filesystem",
            "settings":{"command":settings["codexCommand"],"hasLocalAccess":true}}),
    );
    assert_eq!(source["kind"], "custom");
    assert_eq!(source["settings"]["hasLocalAccess"], true);
    let source_id = &source["id"];
    let project = checked(
        &mut app,
        3,
        json!({"type":"projects.open","sourceId":source_id,"projectPath":checkout}),
    );
    let project_id = &project["id"];
    let original = profile.0.join("linked");
    let workspace = checked(
        &mut app,
        4,
        json!({"type":"projectWorkspaces.create","input":{"projectId":project_id,"sourceId":source_id,
            "destinationPath":original,"start":{"mode":"newBranch","branchName":"linked","startPoint":"HEAD"}}}),
    );
    let workspace_id = &workspace["id"];
    let read_lock = json!({"type":"projectWorkspaces.lock.read","projectId":project_id,
        "workspaceId":workspace_id,"sourceId":source_id});
    let lock = checked(&mut app, 5, read_lock.clone());
    assert_eq!(lock["supported"], true);
    assert_eq!(lock["lockedReason"], Value::Null);

    let update_lock = |locked, expected: Option<&str>, reason: Option<&str>| {
        json!({"type":"projectWorkspaces.lock.update","input":{"projectId":project_id,
            "workspaceId":workspace_id,"sourceId":source_id,"workspacePath":original,
            "locked":locked,"expectedReason":expected,"reason":reason}})
    };
    checked(&mut app, 6, update_lock(true, None, Some("review")));
    assert_eq!(checked(&mut app, 7, read_lock)["lockedReason"], "review");
    let moved = profile.0.join("moved");
    let movement = json!({"type":"projectWorkspaces.move","input":{"projectId":project_id,
        "workspaceId":workspace_id,"sourceId":source_id,"expectedPath":original,"destinationPath":moved}});
    rejected(&mut app, 8, movement.clone(), "unlocked");
    checked(&mut app, 9, update_lock(false, Some("review"), None));
    checked(&mut app, 10, movement);
    assert!(!original.exists() && moved.join(".git").is_file());

    let manual = profile.0.join("reattached");
    fs::rename(&moved, &manual).unwrap();
    git(&checkout, &["worktree", "repair", manual.to_str().unwrap()]);
    let reattached = checked(
        &mut app,
        11,
        json!({"type":"projectWorkspaces.relocate","projectId":project_id,"workspaceId":workspace_id,
            "sourceId":source_id,"destinationPath":manual,"confirmIdentity":true}),
    );
    assert_eq!(reattached["path"], manual.to_str().unwrap());
    let inspection = checked(
        &mut app,
        12,
        json!({"type":"projectWorkspaces.removals.inspect","projectId":project_id,
            "workspaceId":workspace_id,"sourceId":source_id}),
    );
    assert_eq!(inspection["totalFileCount"], 0);

    checked(
        &mut app,
        13,
        json!({"type":"sourceInstances.stop","sourceId":source_id}),
    );
    checked(
        &mut app,
        14,
        json!({"type":"projectWorkspaces.remove","deferred":true,"projectId":project_id,
            "workspaceId":workspace_id,"sourceId":source_id,"expectedPath":manual}),
    );
    app.expect_clean_shutdown();

    let mut app = Application::spawn_with_startup(&profile.0, &[], true);
    assert_eq!(app.receive()["ok"], true);
    checked(
        &mut app,
        2,
        json!({"type":"sourceInstances.start","sourceId":source_id}),
    );
    let database =
        Connection::open(profile.0.join("opencodex-cache/opencodex-cache.sqlite")).unwrap();
    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        let removed = database
            .query_row(
                "SELECT removed_at IS NOT NULL FROM project_workspaces WHERE id=?",
                [workspace_id.as_str().unwrap()],
                |row| row.get::<_, bool>(0),
            )
            .unwrap();
        if removed {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "The scheduled worktree removal was not published."
        );
        thread::sleep(Duration::from_millis(50));
    }
    drop(database);
    let workspaces = checked(
        &mut app,
        3,
        json!({"type":"projectWorkspaces.list","projectId":project_id}),
    );
    assert!(workspaces.as_array().unwrap().iter().any(|entry| {
        entry["id"] == *workspace_id
            && entry["path"] == reattached["path"]
            && entry["removedAt"].is_string()
    }));
    assert!(!manual.exists() && checkout.join(".git").is_dir());
    app.expect_clean_shutdown();
}
