use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use rusqlite::Connection;
use serde_json::{Value, json};

#[path = "support/application.rs"]
mod application;
#[path = "support/custom_source_worktrees.rs"]
mod custom_source_worktrees;
#[path = "support/native_chat.rs"]
mod native_chat;
use application::{Application, TemporaryProfile};
use native_chat::{git, prepare_profile, send_worktree_turn, until_reply};

#[test]
fn test_schedule_should_survive_restart_and_wait_for_compose_activity() {
    let profile = TemporaryProfile::new();
    let (source, root) = prepare_profile(&profile.0);
    let root = Path::new(&root);
    init_git(root);
    let checkout = profile.0.join("deferred");
    let mut app = boot(&profile, &source);
    let id = create_worktree(&mut app, &source, &checkout);
    let fixture = profile.0.join("docker-containers.json");
    fs::write(checkout.join("compose.yaml"), "services: {}\n").unwrap();
    fs::write(
        &fixture,
        json!({"containers":[{"State":"running","Labels":
        format!("com.docker.compose.project.working_dir={}",checkout.display())}]})
        .to_string(),
    )
    .unwrap();

    let compose = checked(
        &mut app,
        21,
        json!({"type":"docker.compose.snapshot.read","sourceId":source,
        "workspaceId":id,"projectPath":checkout}),
    );
    assert_eq!(compose["services"][0]["state"], "running");
    // The saved marker protects stacks even if the user later deletes their Compose file.
    fs::remove_file(checkout.join("compose.yaml")).unwrap();
    let target = json!({"projectId":"project","sourceId":source,"workspaceId":id,"expectedPath":checkout,
        "deferred":true});
    let mut request = target;
    request["type"] = json!("projectWorkspaces.remove");
    checked(
        &mut app,
        4,
        json!({"type":"sourceInstances.stop","sourceId":source}),
    );
    checked(&mut app, 5, request.clone());
    let queue = checked(
        &mut app,
        6,
        json!({"type":"projectWorkspaces.removals.list","projectId":"project"}),
    );
    let first = queue[0]["id"].clone();
    checked(
        &mut app,
        7,
        json!({"type":"projectWorkspaces.removals.cancel","projectId":"project",
        "sourceId":source,"removalId":first}),
    );
    checked(&mut app, 8, request);
    let queued = checked(
        &mut app,
        9,
        json!({"type":"projectWorkspaces.removals.list","projectId":"project"}),
    );
    assert_eq!(queued[0]["deferredState"], "queued");
    assert_ne!(queued[0]["id"], first);
    app.expect_clean_shutdown();

    let mut restarted = boot(&profile, &source);
    wait_for_workspace_notice(&restarted);
    wait_for_workspace_notice(&restarted);
    assert!(
        checkout.exists(),
        "an active stack prevents scheduled deletion"
    );
    fs::write(checkout.join("work-during-removal.txt"), "work in progress").unwrap();
    fs::write(&fixture, "{}").unwrap();
    wait_for_workspace_notice(&restarted);
    wait_for_workspace_notice(&restarted);
    let blocked = checked(
        &mut restarted,
        10,
        json!({"type":"projectWorkspaces.removals.list","projectId":"project"}),
    );
    assert_eq!(blocked[0]["deferredState"], "blocked");
    assert!(
        blocked[0]["blockedReason"]
            .as_str()
            .unwrap()
            .contains("modified")
    );
    assert!(checkout.join("work-during-removal.txt").exists());
    let mut other = boot(&profile, &source);
    checked(
        &mut other,
        10,
        json!({"type":"projectWorkspaces.removals.retry","projectId":"project",
        "sourceId":source,"removalId":blocked[0]["id"],"force":true}),
    );
    let database =
        Connection::open(profile.0.join("opencodex-cache/opencodex-cache.sqlite")).unwrap();
    let deadline = Instant::now() + Duration::from_secs(11);
    loop {
        let removed: bool = database
            .query_row(
                "SELECT removed_at IS NOT NULL FROM project_workspaces WHERE id=?",
                [&id],
                |row| row.get(0),
            )
            .unwrap();
        if removed {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the restarted daemon should consume the saved removal"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(!checkout.exists());
    let remaining = checked(
        &mut other,
        11,
        json!({"type":"projectWorkspaces.removals.list","projectId":"project"}),
    );
    assert_eq!(remaining, json!([]));
    restarted.expect_clean_shutdown();
    other.expect_clean_shutdown();
}

#[test]
fn test_principal_move_should_recover_git_links_and_resume_the_same_conversation() {
    let profile = TemporaryProfile::new();
    let (source, root) = prepare_profile(&profile.0);
    let root = Path::new(&root);
    init_git(root);
    let external = profile.0.join("external");
    let destination = profile.0.join("moved-project");
    let mut app = boot(&profile, &source);
    let id = create_worktree(&mut app, &source, &external);
    let lock = json!({"type":"projectWorkspaces.lock.update","input":{"projectId":"project","workspaceId":id,
        "workspacePath":external,"sourceId":source,"locked":true,"expectedReason":null,"reason":"review pending"}});
    assert_eq!(
        checked(&mut app, 10, lock)["lockedReason"],
        "review pending"
    );
    let move_request = json!({"type":"projectWorkspaces.move","input":{"projectId":"project","workspaceId":"workspace",
        "sourceId":source,"expectedPath":root,"destinationPath":destination}});
    rejected(&mut app, 11, move_request.clone(), "unlocked");
    assert!(root.is_dir() && !destination.exists());
    let unlock = json!({"type":"projectWorkspaces.lock.update","input":{"projectId":"project","workspaceId":id,
        "workspacePath":external,"sourceId":source,"locked":false,"expectedReason":"review pending"}});
    assert_eq!(checked(&mut app, 12, unlock)["lockedReason"], Value::Null);

    let chat = checked(
        &mut app,
        13,
        json!({"type":"threads.create","sourceId":source,"workspaceId":"workspace",
        "projectPath":root}),
    );
    let thread = chat["thread"]["id"].as_str().unwrap();
    send_worktree_turn(&mut app, &source, root, thread, 20);
    let original_identity = node_identity(root);
    fs::write(root.join("compose.yaml"), "services: {}\n").unwrap();
    let fixture = profile.0.join("docker-containers.json");
    fs::write(
        &fixture,
        json!({"failureDirectory":destination}).to_string(),
    )
    .unwrap();
    rejected(&mut app, 14, move_request, "Docker could not complete");
    assert!(!root.exists() && destination.is_dir());
    let pending = checked(
        &mut app,
        15,
        json!({"type":"projectWorkspaces.moves.list","projectId":"project"}),
    );
    assert_eq!(pending[0]["state"], "uncertain");
    assert_eq!(pending[0]["primarySnapshot"]["identity"], original_identity);
    assert_eq!(
        pending[0]["primarySnapshot"]["git"]["checkouts"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    app.expect_clean_shutdown();

    fs::write(&fixture, "{}").unwrap();
    let mut restarted = boot(&profile, &source);
    checked(
        &mut restarted,
        16,
        json!({"type":"projectWorkspaces.moves.reconcile","moveId":pending[0]["id"]}),
    );
    let common = git(
        &external,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    );
    assert_eq!(
        Path::new(&common).canonicalize().unwrap(),
        destination.join(".git").canonicalize().unwrap()
    );
    let opened = checked(
        &mut restarted,
        17,
        json!({"type":"threads.open","sourceId":source,"threadId":thread}),
    );
    assert_eq!(opened["thread"]["projectPath"], json!(destination));
    assert_eq!(opened["turns"][0]["workspaceContext"]["cwd"], json!(root));
    send_worktree_turn(&mut restarted, &source, &destination, thread, 40);

    let relocated = profile.0.join("manual-worktree");
    git(
        &destination,
        &[
            "worktree",
            "move",
            external.to_str().unwrap(),
            relocated.to_str().unwrap(),
        ],
    );
    let workspace = checked(
        &mut restarted,
        18,
        json!({"type":"projectWorkspaces.relocate","projectId":"project",
        "sourceId":source,"workspaceId":id,"destinationPath":relocated,"confirmIdentity":true}),
    );
    assert_eq!(workspace["path"], json!(relocated));
    fs::write(&fixture, json!({"resumeMismatch":relocated}).to_string()).unwrap();
    rejected(
        &mut restarted,
        19,
        json!({"type":"threads.workspace.select","threadId":thread,
        "workspaceId":id}),
        "requested isolated workspace policy",
    );
    fs::write(&fixture, "{}").unwrap();
    checked(
        &mut restarted,
        23,
        json!({"type":"threads.workspace.reconcile","threadId":thread}),
    );
    let history = checked(
        &mut restarted,
        24,
        json!({"type":"threads.workspace.history","threadId":thread}),
    );
    assert_eq!(history[0]["to"]["workspaceId"], id);
    assert_eq!(history[0]["to"]["path"], json!(relocated));
    send_worktree_turn(&mut restarted, &source, &relocated, thread, 80);
    restarted.expect_clean_shutdown();
}

#[test]
fn test_workspace_preparation_should_guard_live_commands_and_use_existing_settings() {
    let profile = TemporaryProfile::new();
    let (source, root) = prepare_profile(&profile.0);
    let root = Path::new(&root);
    init_git(root);
    let mut app = boot(&profile, &source);
    let checkout = profile.0.join("prepare");
    let id = create_worktree(&mut app, &source, &checkout);
    let db = Connection::open(profile.0.join("opencodex-cache/opencodex-cache.sqlite")).unwrap();
    db.execute("INSERT INTO project_commands(id,project_id,name,command,persist_logs,created_at,updated_at)
        VALUES('prepare','project','Preparation','echo fixture',1,'2025-01-01','2025-01-01')",[]).unwrap();
    db.execute(
        "UPDATE projects SET preferences_json=? WHERE id='project'",
        [json!({"workspacePreparation":{"commandId":"prepare"}}).to_string()],
    )
    .unwrap();
    let command = json!({"id":"prepare","name":"Preparation","command":"echo fixture",
        "persistLogs":true,"updatedAt":"2025-01-01","executionMode":"project"});
    let mut input = json!({"projectId":"project","sourceId":source,"workspaceId":id,
        "workspacePath":checkout,"command":command});
    let empty = checked(
        &mut app,
        4,
        json!({"type":"projectWorkspaces.changes.read","input":input}),
    );
    assert_eq!(empty["hasChanges"], false);
    fs::write(checkout.join("work.txt"), "fixture").unwrap();
    let measured = checked(
        &mut app,
        5,
        json!({"type":"projectWorkspaces.diskUsage.read","input":input}),
    );
    assert_eq!(measured["fileCount"], 1);
    assert_eq!(measured["logicalBytes"], 7);
    let changed = checked(
        &mut app,
        6,
        json!({"type":"projectWorkspaces.changes.read","input":input}),
    );
    assert_eq!(changed["hasChanges"], true);
    assert!(changed["lastChangedAt"].is_string());
    let activity = checked(
        &mut app,
        12,
        json!({"type":"projectWorkspaces.activity","projectId":"project"}),
    );
    let observed = activity
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["workspaceId"] == id)
        .unwrap();
    assert_eq!(observed["changes"]["state"], "cached");
    checked(
        &mut app,
        13,
        json!({"type":"projectWorkspaces.rename","projectId":"project","workspaceId":id,
        "name":"Ready to prepare"}),
    );
    let progress = json!({"type":"projectWorkspaces.workStatus.update","input":{"projectId":"project",
        "sourceId":source,"workspaceId":id,"workspacePath":checkout,"workStatus":"completed",
        "expectedWorkStatus":"active","expectedCompletedAt":null}});
    let completed = checked(&mut app, 14, progress.clone());
    assert_eq!(completed["name"], "Ready to prepare");
    assert_eq!(
        checked(&mut app, 15, progress)["completedAt"],
        completed["completedAt"]
    );
    input["command"]["command"] = json!("different reviewed command");
    rejected(
        &mut app,
        7,
        json!({"type":"projectWorkspaces.prepare","input":input}),
        "command changed",
    );
    input["command"] = command;
    let run = checked(
        &mut app,
        8,
        json!({"type":"projectWorkspaces.prepare","input":input}),
    );
    assert_eq!(run["status"], "running");
    let mut other = boot(&profile, &source);
    let moved = profile.0.join("moved-preparation");
    let movement = json!({"type":"projectWorkspaces.move","input":{
        "projectId":"project","sourceId":source,"workspaceId":id,"destinationPath":moved}});
    rejected(&mut other, 9, movement.clone(), "managed commands");
    assert!(checkout.exists() && !moved.exists());
    app.request(10, json!({"type":"projectCommands.stop","runId":run["id"]}));
    loop {
        let frame = app.receive();
        let event = &frame["notice"]["event"];
        if event["type"] == "projectCommand.exited" {
            assert_eq!(event["status"], "killed");
            break;
        }
    }
    assert_eq!(
        fs::read_to_string(run["logPath"].as_str().unwrap()).unwrap(),
        "prepared fixture\n"
    );
    checked(&mut other, 11, movement);
    app.expect_clean_shutdown();
    other.expect_clean_shutdown();
}

/// Opens the Rust backend and waits for the selected source to complete its handshake.
fn boot(profile: &TemporaryProfile, source: &str) -> Application {
    let mut app = Application::spawn_with_startup(&profile.0, &[], true);
    assert_eq!(app.receive()["result"]["defaultSourceId"], source);
    checked(&mut app, 2, json!({"type":"app.bootstrap"}));
    app
}

/// Creates an empty fixture commit without hooks, user configuration or a remote repository.
fn init_git(root: &Path) {
    git(root, &["init", "-b", "main"]);
    let tree = git(root, &["write-tree"]);
    let commit = git(
        root,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit-tree",
            &tree,
            "-m",
            "fixture",
        ],
    );
    git(root, &["update-ref", "refs/heads/main", &commit]);
}

/// Confirms the directory proof can also be read by the compatibility backend.
fn node_identity(root: &Path) -> String {
    let output = Command::new("node").args(["--input-type=module","-e",
        "import {lstatSync} from 'node:fs'; const s=lstatSync(process.argv[1],{bigint:true}); console.log([s.dev,s.ino,s.birthtimeNs].join(':'));"])
        .arg(root).output().unwrap();
    assert!(output.status.success());
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

/// Creates a managed local worktree using the same operation as Electron.
fn create_worktree(app: &mut Application, source: &str, path: &Path) -> String {
    checked(app, 3, json!({"type":"projectWorkspaces.create","input":{"projectId":"project","sourceId":source,
        "destinationPath":path,"start":{"mode":"newBranch","branchName":"fixture-branch","startPoint":"HEAD"}}}))
        ["id"].as_str().unwrap().to_owned()
}

/// Returns one confirmed result, preserving notices for scenarios that explicitly wait for them.
fn checked(app: &mut Application, id: u64, request: Value) -> Value {
    app.request(id, request);
    let (reply, _) = until_reply(app, id);
    assert_eq!(reply["ok"], true, "{reply}");
    reply["result"].clone()
}

/// Checks that the expected guard denied an operation.
fn rejected(app: &mut Application, id: u64, request: Value, reason: &str) {
    app.request(id, request);
    let (reply, _) = until_reply(app, id);
    assert_eq!(reply["ok"], false, "{reply}");
    assert!(reply.to_string().contains(reason), "{reply}");
}

/// Waits for the scheduler to claim or defer its first request.
fn wait_for_workspace_notice(app: &Application) {
    loop {
        let frame = app.receive();
        if frame["notice"]["event"]["type"] == "projectWorkspaces.changed" {
            return;
        }
    }
}
