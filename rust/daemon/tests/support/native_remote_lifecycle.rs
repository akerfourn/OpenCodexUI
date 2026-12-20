use std::fs;

use rusqlite::Connection;
use serde_json::{Value, json};

use super::{
    PROJECT_PATH, TemporaryProfile, boot, checked, create_ssh, create_thread, open_project,
    prepare_launchers, rejected, send_turn, until_reply, workspace_files::file_environment,
};

#[test]
fn test_remote_primary_move_should_reconcile_a_lost_source_reply_and_preserve_project_identity() {
    let profile = TemporaryProfile::new();
    let environment = file_environment(&profile.0);
    let mut app = boot(&profile.0, &environment);
    let ssh = create_ssh(&mut app, 2, "first.invalid");
    let source = ssh["id"].as_str().unwrap();
    let old = "/workspaces/Imported";
    let new = "/workspaces/Project moved on SSH";
    let filesystem = profile.0.join("ssh-first/filesystem");
    let from = filesystem.join(old.trim_start_matches('/'));
    let to = filesystem.join(new.trim_start_matches('/'));
    fs::write(from.join("notes.txt"), "preserve remote files").unwrap();
    let project = open_project(&mut app, 3, source, old);
    let project_id = &project["id"];
    let workspaces = checked(
        &mut app,
        4,
        json!({"type":"projectWorkspaces.list","projectId":project_id}),
    );
    let primary = &workspaces[0]["id"];
    let thread = create_thread(&mut app, 5, source, old);
    let original_turn = send_turn(
        &mut app,
        6,
        json!({"type":"turn.start","threadId":thread,"sourceId":source,"projectPath":old,
            "text":"Before moving the project"}),
    );

    fs::write(filesystem.join("drop-primary-move-acknowledgement"), "").unwrap();
    app.request(
        7,
        json!({"type":"projectWorkspaces.move","input":{"projectId":project_id,"workspaceId":primary,
            "sourceId":source,"expectedPath":old,"destinationPath":new}}),
    );
    let (reply, _) = until_reply(&app, 7);
    assert_eq!(reply["ok"], false, "{reply}");
    let pending = checked(
        &mut app,
        8,
        json!({"type":"projectWorkspaces.moves.list","projectId":project_id}),
    );
    assert_eq!(pending[0]["state"], "uncertain");
    assert_eq!(pending[0]["workspacePath"], old);
    assert_eq!(pending[0]["destinationPath"], new);
    assert!(pending[0]["gitExitCode"].is_null());
    assert!(!from.exists());
    assert_eq!(
        fs::read_to_string(to.join("notes.txt")).unwrap(),
        "preserve remote files"
    );
    assert!(
        profile
            .0
            .join("ssh-second/filesystem/workspaces/Imported")
            .is_dir()
    );
    app.expect_clean_shutdown();

    let mut app = boot(&profile.0, &environment);
    checked(
        &mut app,
        9,
        json!({"type":"projectWorkspaces.moves.reconcile","moveId":pending[0]["id"]}),
    );
    let projects = checked(&mut app, 10, json!({"type":"projects.list"}));
    assert!(projects.as_array().unwrap().iter().any(|entry| {
        entry["id"] == *project_id && entry["sourceId"] == source && entry["path"] == new
    }));
    let workspaces = checked(
        &mut app,
        11,
        json!({"type":"projectWorkspaces.list","projectId":project_id}),
    );
    assert_eq!(workspaces[0]["id"], *primary);
    assert_eq!(workspaces[0]["path"], new);
    let fixture = profile.0.join("ssh-first/docker-containers.json");
    let next_input = json!({"type":"turn.start","threadId":thread,"sourceId":source,"projectPath":new,
        "text":"After recovering the move"});
    fs::write(
        &fixture,
        json!({"threadReadCwd":"/workspaces/unrelated checkout"}).to_string(),
    )
    .unwrap();
    rejected(&mut app, 12, next_input.clone(), "different identity");
    fs::write(
        &fixture,
        json!({"threadReadCwd":old.to_lowercase(),"threadResumeCwd":old.to_lowercase()})
            .to_string(),
    )
    .unwrap();
    let next_turn = send_turn(&mut app, 13, next_input);
    fs::remove_file(fixture).unwrap();
    let database =
        Connection::open(profile.0.join("opencodex-cache/opencodex-cache.sqlite")).unwrap();
    let pending_rebind = || -> bool {
        database
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM workspace_thread_relocations WHERE thread_id=?)",
                [&thread],
                |row| row.get(0),
            )
            .unwrap()
    };
    assert!(
        pending_rebind(),
        "Codex still reports the historical indexed path"
    );
    let opened = checked(
        &mut app,
        14,
        json!({"type":"threads.open","threadId":thread,"sourceId":source}),
    );
    assert_eq!(opened["thread"]["projectPath"], new);
    assert_eq!(opened["turns"][0]["id"], original_turn);
    assert_eq!(opened["turns"][0]["workspaceContext"]["cwd"], old);
    assert_eq!(opened["turns"][1]["id"], next_turn);
    assert_eq!(opened["turns"][1]["workspaceContext"]["cwd"], new);
    send_turn(
        &mut app,
        15,
        json!({"type":"turn.start","threadId":thread,"sourceId":source,"projectPath":new,
            "text":"Confirm the updated conversation metadata"}),
    );
    assert!(
        !pending_rebind(),
        "Codex confirmed both the runtime and indexed paths"
    );
    assert_eq!(
        checked(
            &mut app,
            16,
            json!({"type":"projectWorkspaces.moves.list","projectId":project_id})
        ),
        json!([])
    );
    app.expect_clean_shutdown();
}

#[test]
fn test_remote_removal_should_require_reviewed_consent_and_recover_with_a_receipt() {
    let profile = TemporaryProfile::new();
    let environment = prepare_launchers(&profile.0);
    let mut app = boot(&profile.0, &environment);
    let ssh = create_ssh(&mut app, 2, "first.invalid");
    let source = ssh["id"].as_str().unwrap();
    let project = open_project(&mut app, 3, source, PROJECT_PATH);
    let path = "/worktrees/remove cut";
    let workspace = checked(
        &mut app,
        4,
        json!({"type":"projectWorkspaces.create","input":{
        "projectId":project["id"],"sourceId":source,"destinationPath":path,"start":{"mode":"newBranch","branchName":"remove-me","startPoint":"HEAD"}}}),
    );
    let fixture = profile.0.join("ssh-first/filesystem/worktrees/remove cut");
    fs::write(fixture.join("dirty.txt"), "preserve until confirmed").unwrap();
    let inspect = checked(
        &mut app,
        5,
        json!({"type":"projectWorkspaces.removals.inspect","projectId":project["id"],"workspaceId":workspace["id"],"sourceId":source,"expectedPath":path}),
    );
    assert_eq!(
        inspect["files"],
        json!([{"path":"dirty.txt","kind":"untracked"}])
    );
    let remove = |force, expected: Option<&str>| json!({"type":"projectWorkspaces.remove","projectId":project["id"],"workspaceId":workspace["id"],"sourceId":source,"expectedPath":expected,"force":force});
    rejected(&mut app, 6, remove(false, Some(path)), "Save or remove");
    rejected(&mut app, 7, remove(true, None), "confirmation");
    assert!(fixture.join("dirty.txt").is_file());
    app.request(8, remove(true, Some(path)));
    let (reply, _) = until_reply(&app, 8);
    assert_eq!(reply["ok"], false, "{reply}");
    let pending = checked(
        &mut app,
        9,
        json!({"type":"projectWorkspaces.removals.list","projectId":project["id"]}),
    );
    assert!(pending[0]["gitExitCode"].is_null());
    assert!(!fixture.exists());
    app.expect_clean_shutdown();
    let mut app = boot(&profile.0, &environment);
    checked(
        &mut app,
        10,
        json!({"type":"projectWorkspaces.removals.reconcile","removalId":pending[0]["id"]}),
    );
    assert_eq!(
        checked(
            &mut app,
            11,
            json!({"type":"projectWorkspaces.removals.list","projectId":project["id"]})
        ),
        json!([])
    );
    let rows = checked(
        &mut app,
        12,
        json!({"type":"projectWorkspaces.list","projectId":project["id"]}),
    );
    assert!(
        rows.as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["id"] == workspace["id"] && entry["removedAt"].is_string())
    );
    let queued_path = "/worktrees/queued remote";
    let queued = checked(
        &mut app,
        14,
        json!({"type":"projectWorkspaces.create","input":{
        "projectId":project["id"],"sourceId":source,"destinationPath":queued_path,"start":{"mode":"newBranch","branchName":"queued-removal","startPoint":"HEAD"}}}),
    );
    checked(
        &mut app,
        15,
        json!({"type":"projectWorkspaces.remove","deferred":true,
        "projectId":project["id"],"workspaceId":queued["id"],"sourceId":source,"expectedPath":queued_path}),
    );
    for id in 16..=19 {
        app.request(
            id,
            json!({"type":"projectWorkspaces.list","projectId":project["id"]}),
        );
        let (reply, events) = until_reply(&app, id);
        assert_eq!(reply["ok"], true, "{reply}");
        if reply["result"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["id"] == queued["id"] && entry["removedAt"].is_string())
        {
            break;
        }
        assert!(id < 19, "The deferred remote removal was not published.");
        let is_change = |event: &Value| event["type"] == "projectWorkspaces.changed";
        if !events.iter().any(is_change) {
            while !is_change(&app.receive()["notice"]["event"]) {}
        }
    }
    app.expect_clean_shutdown();
}

#[test]
fn test_remote_move_should_reconcile_a_lost_reply_and_resume_the_same_chat() {
    let profile = TemporaryProfile::new();
    let environment = prepare_launchers(&profile.0);
    let mut app = boot(&profile.0, &environment);
    let ssh = create_ssh(&mut app, 2, "first.invalid");
    let source = ssh["id"].as_str().unwrap();
    let project = open_project(&mut app, 3, source, PROJECT_PATH);
    let old = "/worktrees/old remote";
    let new = "/worktrees/moved disconnect";
    let workspace = checked(
        &mut app,
        4,
        json!({"type":"projectWorkspaces.create","input":{
        "projectId":project["id"],"sourceId":source,"destinationPath":old,"start":{"mode":"newBranch","branchName":"move-test","startPoint":"HEAD"}}}),
    );
    let thread = create_thread(&mut app, 5, source, old);
    let first = send_turn(
        &mut app,
        6,
        json!({"type":"turn.start","threadId":thread,"sourceId":source,"projectPath":old,"text":"Before the move"}),
    );
    app.request(
        7,
        json!({"type":"projectWorkspaces.move","input":{"projectId":project["id"],
        "workspaceId":workspace["id"],"sourceId":source,"expectedPath":old,"destinationPath":new}}),
    );
    let (reply, _) = until_reply(&app, 7);
    assert_eq!(reply["ok"], false, "{reply}");
    let pending = checked(
        &mut app,
        8,
        json!({"type":"projectWorkspaces.moves.list","projectId":project["id"]}),
    );
    assert_eq!(pending[0]["workspacePath"], old);
    assert_eq!(pending[0]["destinationPath"], new);
    assert!(pending[0]["gitExitCode"].is_null());
    app.expect_clean_shutdown();

    let mut app = boot(&profile.0, &environment);
    checked(
        &mut app,
        9,
        json!({"type":"projectWorkspaces.moves.reconcile","moveId":pending[0]["id"]}),
    );
    let entries = checked(
        &mut app,
        10,
        json!({"type":"projectWorkspaces.list","projectId":project["id"]}),
    );
    assert!(
        entries
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["id"] == workspace["id"] && entry["path"] == new)
    );
    let second = send_turn(
        &mut app,
        11,
        json!({"type":"turn.start","threadId":thread,"sourceId":source,"projectPath":new,"text":"After the move"}),
    );
    let opened = checked(
        &mut app,
        12,
        json!({"type":"threads.open","threadId":thread,"sourceId":source}),
    );
    assert_eq!(opened["turns"][0]["id"], first);
    assert_eq!(opened["turns"][0]["workspaceContext"]["cwd"], old);
    assert_eq!(opened["turns"][1]["id"], second);
    assert_eq!(opened["turns"][1]["workspaceContext"]["cwd"], new);
    assert_eq!(
        checked(
            &mut app,
            13,
            json!({"type":"projectWorkspaces.moves.list","projectId":project["id"]})
        ),
        json!([])
    );
    app.expect_clean_shutdown();
}

#[test]
fn test_remote_removal_should_keep_failed_scheduled_dispatch_available_for_reconciliation() {
    let profile = TemporaryProfile::new();
    let environment = prepare_launchers(&profile.0);
    let mut app = boot(&profile.0, &environment);
    let ssh = create_ssh(&mut app, 2, "first.invalid");
    let source = ssh["id"].as_str().unwrap();
    let project = open_project(&mut app, 3, source, PROJECT_PATH);
    let path = "/worktrees/queued refused";
    let workspace = checked(
        &mut app,
        4,
        json!({"type":"projectWorkspaces.create","input":{
        "projectId":project["id"],"sourceId":source,"destinationPath":path,"start":{"mode":"newBranch","branchName":"refused","startPoint":"HEAD"}}}),
    );
    app.request(
        5,
        json!({"type":"projectWorkspaces.remove","deferred":true,
        "projectId":project["id"],"workspaceId":workspace["id"],"sourceId":source,"expectedPath":path}),
    );
    let (scheduled, events) = until_reply(&app, 5);
    assert_eq!(scheduled["ok"], true, "{scheduled}");
    let is_removal_error = |event: &Value| {
        event["type"] == "error" && event["requestType"] == "projectWorkspaces.remove"
    };
    if !events.iter().any(is_removal_error) {
        while !is_removal_error(&app.receive()["notice"]["event"]) {}
    }
    let list = json!({"type":"projectWorkspaces.removals.list","projectId":project["id"]});
    let pending = checked(&mut app, 6, list.clone());
    assert_eq!(pending[0]["state"], "uncertain");
    assert_eq!(pending[0]["gitExitCode"], 1);
    checked(
        &mut app,
        7,
        json!({"type":"projectWorkspaces.removals.reconcile","removalId":pending[0]["id"]}),
    );
    assert_eq!(checked(&mut app, 8, list), json!([]));
    assert!(
        profile
            .0
            .join("ssh-first/filesystem/worktrees/queued refused")
            .is_dir()
    );
    app.expect_clean_shutdown();
}

#[test]
fn test_remote_lock_should_require_the_exact_reviewed_reason_before_changing_git() {
    let profile = TemporaryProfile::new();
    let environment = prepare_launchers(&profile.0);
    let mut app = boot(&profile.0, &environment);
    let ssh = create_ssh(&mut app, 2, "first.invalid");
    let source = ssh["id"].as_str().unwrap();
    let project = open_project(&mut app, 3, source, PROJECT_PATH);
    let path = "/worktrees/locked checkout";
    let workspace = checked(
        &mut app,
        4,
        json!({"type":"projectWorkspaces.create","input":{
        "projectId":project["id"],"sourceId":source,"destinationPath":path,"start":{"mode":"newBranch","branchName":"locks","startPoint":"HEAD"}}}),
    );
    let read = json!({"type":"projectWorkspaces.lock.read","projectId":project["id"],"workspaceId":workspace["id"],"sourceId":source});
    let update = |locked, expected: Option<&str>, reason: Option<&str>| {
        json!({"type":"projectWorkspaces.lock.update","input":{"projectId":project["id"],
            "workspaceId":workspace["id"],"sourceId":source,"workspacePath":path,
            "locked":locked,"expectedReason":expected,"reason":reason}})
    };

    let state = checked(&mut app, 5, read.clone());
    assert_eq!(state["supported"], true);
    assert!(state["lockedReason"].is_null());
    let reason = "révision d'Émilie";
    let locked = checked(&mut app, 6, update(true, None, Some(reason)));
    assert_eq!(locked["lockedReason"], reason);
    rejected(
        &mut app,
        7,
        update(false, Some(""), None),
        "Git lock changed",
    );
    assert_eq!(checked(&mut app, 8, read.clone()), locked);
    rejected(
        &mut app,
        9,
        json!({"type":"projectWorkspaces.move","input":{"projectId":project["id"],
            "workspaceId":workspace["id"],"sourceId":source,"expectedPath":path,
            "destinationPath":"/worktrees/lock protects this checkout"}}),
        "unlocked Git worktree",
    );
    let unlocked = checked(&mut app, 10, update(false, Some(reason), None));
    assert_eq!(unlocked, state);
    assert_eq!(checked(&mut app, 11, read), unlocked);
    app.expect_clean_shutdown();
}

#[test]
fn test_remote_reattachment_should_wait_for_git_to_register_manually_moved_checkout() {
    let profile = TemporaryProfile::new();
    let environment = prepare_launchers(&profile.0);
    let mut app = boot(&profile.0, &environment);
    let ssh = create_ssh(&mut app, 2, "first.invalid");
    let source = ssh["id"].as_str().unwrap();
    let project = open_project(&mut app, 3, source, PROJECT_PATH);
    let old = "/worktrees/manual origin";
    let new = "/worktrees/manual destination";
    let workspace = checked(
        &mut app,
        4,
        json!({"type":"projectWorkspaces.create","input":{
        "projectId":project["id"],"sourceId":source,"destinationPath":old,"start":{"mode":"newBranch","branchName":"reattach","startPoint":"HEAD"}}}),
    );
    let root = profile.0.join("ssh-first/filesystem");
    fs::rename(
        root.join("worktrees/manual origin"),
        root.join("worktrees/manual destination"),
    )
    .unwrap();
    let attach = json!({"type":"projectWorkspaces.relocate","projectId":project["id"],
        "workspaceId":workspace["id"],"sourceId":source,"destinationPath":new,"confirmIdentity":true});
    rejected(&mut app, 5, attach.clone(), "Repair the Git worktree links");

    let registry = root.join("created-worktrees.json");
    let mut entries: Value = serde_json::from_slice(&fs::read(&registry).unwrap()).unwrap();
    entries[0]["destination"] = json!(new);
    fs::write(&registry, entries.to_string()).unwrap();
    let attached = checked(&mut app, 6, attach.clone());
    assert_eq!(attached["id"], workspace["id"]);
    assert_eq!(attached["path"], new);
    assert_eq!(checked(&mut app, 7, attach), attached);
    app.expect_clean_shutdown();
}
