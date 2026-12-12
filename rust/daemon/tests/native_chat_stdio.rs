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
