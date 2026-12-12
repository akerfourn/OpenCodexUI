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
            .contains("available project workspace")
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

#[test]
fn test_native_worktree_should_register_create_discover_and_resume_with_its_isolated_policy() {
    let profile = TemporaryProfile::new();
    let (source, _) = prepare_profile(&profile.0);
    let repository = profile.0.join("repository");
    fs::create_dir(&repository).unwrap();
    git(&repository, &["init", "-b", "main"]);
    git(&repository, &["add", "--all"]);
    let tree = git(&repository, &["write-tree"]);
    let head = git(
        &repository,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit-tree",
            &tree,
            "-m",
            "Fixture",
        ],
    );
    git(&repository, &["update-ref", "refs/heads/main", &head]);
    let mut app = Application::spawn(&profile.0, &[]);
    assert_eq!(app.receive()["ok"], true);
    app.request(
        2,
        json!({"type":"projects.pickDirectory","mode":"open","sourceId":source}),
    );
    let chooser = app.receive();
    assert_eq!(chooser["params"]["type"], "pickProjectDirectory");
    app.send(json!({"kind":"response","id":chooser["id"],"ok":true,"result":repository}));
    let (opened, _) = until_reply(&app, 2);
    let project = opened["result"]["id"]
        .as_str()
        .expect("registered Git project");
    let checkout = profile.0.join("isolated");
    app.request(
        3,
        json!({"type":"projectWorkspaces.create","input":{"projectId":project,
        "sourceId":source,"destinationPath":checkout,"name":"Secondary",
        "start":{"mode":"detached","startPoint":"HEAD"}}}),
    );
    let (created, _) = until_reply(&app, 3);
    assert_eq!(created["ok"], true, "{created}");
    let workspace = created["result"]["id"].as_str().unwrap();
    let imported = profile.0.join("external");
    git(
        &repository,
        &[
            "worktree",
            "add",
            "--detach",
            imported.to_str().unwrap(),
            &head,
        ],
    );
    app.request(
        4,
        json!({"type":"projectWorkspaces.discover","sourceId":source,"projectId":project}),
    );
    let (discovered, _) = until_reply(&app, 4);
    assert_eq!(discovered["ok"], true, "{discovered}");
    assert_eq!(
        discovered["result"]["workspaces"].as_array().unwrap().len(),
        3
    );
    app.request(5, json!({"type":"threads.create","sourceId":source,"projectPath":checkout,"workspaceId":workspace}));
    let (created_thread, _) = until_reply(&app, 5);
    assert_eq!(created_thread["ok"], true, "{created_thread}");
    let thread = created_thread["result"]["thread"]["id"].as_str().unwrap();
    send_worktree_turn(&mut app, &source, &checkout, thread, 6);
    let pending = profile.0.join("pending");
    git(
        &repository,
        &[
            "worktree",
            "add",
            "--detach",
            pending.to_str().unwrap(),
            &head,
        ],
    );
    let common = git(
        &repository,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    );
    let database =
        Connection::open(profile.0.join("opencodex-cache/opencodex-cache.sqlite")).unwrap();
    database.execute("INSERT INTO workspace_creations (id,workspace_id,project_id,source_id,primary_workspace_id,
        project_path,repository_path,destination_path,start_json,state,expected_head)
        SELECT 'interrupted','recovered',project_id,source_id,id,path,?2,?3,'{}','submitting',?4 FROM project_workspaces
        WHERE project_id=?1 AND is_primary=1", params![project,common,pending.to_str().unwrap(),head]).unwrap();
    app.expect_clean_shutdown();

    let mut restarted = Application::spawn(&profile.0, &[]);
    assert_eq!(restarted.receive()["ok"], true);
    restarted.request(
        2,
        json!({"type":"threads.open","sourceId":source,"threadId":thread}),
    );
    let (opened, _) = until_reply(&restarted, 2);
    assert_eq!(
        opened["result"]["turns"][0]["workspaceContext"]["workspaceId"],
        workspace
    );
    let config = checkout.join(".codex/config.toml");
    let previous = fs::read_to_string(&config).unwrap();
    fs::write(
        &config,
        previous.replace("enabled = false", "enabled = true"),
    )
    .unwrap();
    restarted.request(3, json!({"type":"turn.start","sourceId":source,"threadId":thread,"projectPath":checkout,"text":"blocked"}));
    let (blocked, _) = until_reply(&restarted, 3);
    assert_eq!(blocked["ok"], false, "{blocked}");
    assert!(
        blocked["message"]
            .as_str()
            .unwrap()
            .contains("exact workspace profile")
    );
    fs::write(config, previous).unwrap();
    send_worktree_turn(&mut restarted, &source, &checkout, thread, 4);
    let reconcile =
        json!({"type":"projectWorkspaces.creations.reconcile","creationId":"interrupted"});
    restarted.request(5, reconcile.clone());
    assert_eq!(
        restarted.receive()["ok"],
        false,
        "an ambiguous operation must not be replayed"
    );
    database
        .execute(
            "UPDATE workspace_creations SET git_confirmed = 1 WHERE id='interrupted'",
            [],
        )
        .unwrap();
    restarted.request(6, reconcile);
    let (recovered, _) = until_reply(&restarted, 6);
    assert_eq!(recovered["result"]["id"], "recovered", "{recovered}");
    let moved = profile.0.join("relocated");
    let nested = imported.join("nested");
    restarted.request(16,json!({"type":"projectWorkspaces.move","input":{"projectId":project,
        "workspaceId":workspace,"sourceId":source,"expectedPath":checkout,"destinationPath":nested}}));
    assert_eq!(until_reply(&restarted, 16).0["ok"], false);
    assert!(checkout.exists() && !nested.exists());
    database.execute("INSERT INTO workspace_execution_reservations
        (id,workspace_id,project_id,source_id,cwd,thread_id,state) VALUES ('busy',?,?,?,?,?,'running')",
        params![workspace,project,source,checkout.to_str().unwrap(),thread]).unwrap();
    restarted.request(17,json!({"type":"projectWorkspaces.move","input":{"projectId":project,
        "workspaceId":workspace,"sourceId":source,"expectedPath":checkout,"destinationPath":moved}}));
    assert_eq!(until_reply(&restarted, 17).0["ok"], false);
    assert!(checkout.exists() && !moved.exists());
    database
        .execute(
            "DELETE FROM workspace_execution_reservations WHERE id='busy'",
            [],
        )
        .unwrap();
    let intermediate = profile.0.join("intermediate");
    restarted.request(7,json!({"type":"projectWorkspaces.move","input":{"projectId":project,
        "workspaceId":workspace,"sourceId":source,"expectedPath":checkout,"destinationPath":intermediate}}));
    let (movement, _) = until_reply(&restarted, 7);
    assert_eq!(movement["ok"], true, "{movement}");
    assert!(!checkout.exists());
    assert!(intermediate.is_dir());
    restarted.request(18,json!({"type":"projectWorkspaces.move","input":{"projectId":project,
        "workspaceId":workspace,"sourceId":source,"expectedPath":intermediate,"destinationPath":moved}}));
    let (movement, _) = until_reply(&restarted, 18);
    assert_eq!(movement["ok"], true, "{movement}");
    assert!(!intermediate.exists());
    assert!(moved.is_dir());
    let current: String = database
        .query_row("SELECT cwd FROM threads WHERE id=?", [thread], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(current, moved.to_str().unwrap());
    let relocated_config = moved.join(".codex/config.toml");
    let generated = fs::read_to_string(&relocated_config).unwrap();
    let edited = format!("{generated}# User comment\n");
    fs::write(&relocated_config, &edited).unwrap();
    restarted.request(
        19,
        json!({"type":"turn.start","threadId":thread,"sourceId":source,
        "projectPath":moved,"text":"Do not replace user changes"}),
    );
    let (blocked, _) = until_reply(&restarted, 19);
    assert_eq!(blocked["ok"], false, "{blocked}");
    assert_eq!(fs::read_to_string(&relocated_config).unwrap(), edited);
    fs::write(&relocated_config, generated).unwrap();
    send_worktree_turn(&mut restarted, &source, &moved, thread, 11);
    restarted.request(
        8,
        json!({"type":"projectWorkspaces.removals.inspect","projectId":project,
        "workspaceId":workspace,"sourceId":source}),
    );
    let (inspection, _) = until_reply(&restarted, 8);
    assert_eq!(inspection["ok"], true, "{inspection}");
    assert!(inspection["result"]["totalFileCount"].as_u64().unwrap() > 0);
    restarted.request(
        9,
        json!({"type":"projectWorkspaces.remove","projectId":project,
        "workspaceId":workspace,"sourceId":source,"expectedPath":moved}),
    );
    assert_eq!(until_reply(&restarted, 9).0["ok"], false);
    assert!(moved.join(".codex/config.toml").exists());
    restarted.request(
        10,
        json!({"type":"projectWorkspaces.remove","projectId":project,
        "workspaceId":workspace,"sourceId":source,"expectedPath":moved,"force":true}),
    );
    let (removed, _) = until_reply(&restarted, 10);
    assert_eq!(removed["ok"], true, "{removed}");
    assert!(!moved.exists());
    let retained: (i64, i64, i64) = database
        .query_row(
            "SELECT COUNT(*), SUM(cwd=?2), SUM(cwd=?3) FROM turn_workspace_contexts WHERE workspace_id=?1",
            params![workspace, checkout.to_str().unwrap(), moved.to_str().unwrap()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        retained,
        (3, 2, 1),
        "removal must retain the conversation's historical locations"
    );
    let recovered_path = recovered["result"]["path"].as_str().unwrap();
    let journal_target = profile.0.join("journal-moved");
    let admin = git(
        Path::new(recovered_path),
        &["rev-parse", "--absolute-git-dir"],
    );
    database.execute("INSERT INTO workspace_moves (id,workspace_id,project_id,source_id,primary_workspace_id,
        project_path,workspace_path,destination_path,repository_path,git_directory,expected_head,state)
        SELECT 'lost-move',w.id,w.project_id,w.source_id,p.id,p.path,w.path,?1,?2,?3,?4,'submitting'
        FROM project_workspaces w JOIN project_workspaces p ON p.project_id=w.project_id AND p.is_primary=1
        WHERE w.id='recovered'",params![journal_target.to_str().unwrap(),common,admin,head]).unwrap();
    let reconcile_move = json!({"type":"projectWorkspaces.moves.reconcile","moveId":"lost-move"});
    restarted.request(12, reconcile_move.clone());
    assert_eq!(until_reply(&restarted, 12).0["ok"], false);
    assert!(
        Path::new(recovered_path).exists(),
        "recovery must not replay Git"
    );
    git(
        &repository,
        &[
            "worktree",
            "move",
            "--",
            recovered_path,
            journal_target.to_str().unwrap(),
        ],
    );
    restarted.request(13, reconcile_move);
    let (reconciled, _) = until_reply(&restarted, 13);
    assert_eq!(reconciled["ok"], true, "{reconciled}");
    database.execute("INSERT INTO workspace_removals (id,workspace_id,project_id,source_id,primary_workspace_id,
        project_path,workspace_path,repository_path,state)
        SELECT 'lost-removal',w.id,w.project_id,w.source_id,p.id,p.path,w.path,?1,'submitting'
        FROM project_workspaces w JOIN project_workspaces p ON p.project_id=w.project_id AND p.is_primary=1
        WHERE w.id='recovered'",[common]).unwrap();
    git(
        &repository,
        &["worktree", "remove", "--", journal_target.to_str().unwrap()],
    );
    restarted.request(
        15,
        json!({"type":"projectWorkspaces.removals.reconcile","removalId":"lost-removal"}),
    );
    let (reconciled, _) = until_reply(&restarted, 15);
    assert_eq!(reconciled["ok"], true, "{reconciled}");
    restarted.expect_clean_shutdown();
}

/// Exercises the approval and completion of an isolated turn with a mocked external Codex.
fn send_worktree_turn(app: &mut Application, source: &str, path: &Path, thread: &str, id: u64) {
    app.request(id, json!({"type":"turn.start","sourceId":source,"projectPath":path,"threadId":thread,"text":"Worktree"}));
    let approval = loop {
        let frame = app.receive();
        assert_ne!(frame["id"], id, "{frame}");
        let event = &frame["notice"]["event"];
        if event["type"] == "approval.requested" {
            break event["approval"]["id"].clone();
        }
    };
    app.request(
        id + 10,
        json!({"type":"approval.respond","approvalId":approval,"decision":"decline"}),
    );
    let mut expected = [false; 3];
    while !expected.iter().all(|seen| *seen) {
        let frame = app.receive();
        if frame["id"] == id {
            assert_eq!(frame["ok"], true, "{frame}");
            expected[0] = true;
        }
        if frame["id"] == id + 10 {
            assert_eq!(frame["ok"], true, "{frame}");
            expected[1] = true;
        }
        if frame["notice"]["event"]["type"] == "turn.completed" {
            expected[2] = true;
        }
    }
}

/// Creates and inspects a Git repository only inside the isolated test profile.
fn git(path: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(path)
        .env("GIT_AUTHOR_DATE", "2025-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2025-01-01T00:00:00Z")
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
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
        json!({"codexCommand": format!("\"{node}\" \"{}\" \"{}\"", fixture.display(), profile.join("transcript.json").display())}).to_string(),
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
