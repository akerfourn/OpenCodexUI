use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use rusqlite::{Connection, params};
use serde_json::{Value, json};

#[path = "support/application.rs"]
mod application;
#[allow(dead_code)]
#[path = "support/native_chat.rs"]
mod native_chat;

use application::{Application, TemporaryProfile};
use native_chat::{send_turn, until_reply};

#[path = "support/fixture_files.rs"]
mod fixture_files;
#[path = "support/native_remote_git.rs"]
mod git_tools;
#[path = "support/native_remote_lifecycle.rs"]
mod lifecycle;
#[cfg(windows)]
#[path = "support/native_windows_source.rs"]
mod windows_source;
#[path = "support/native_remote_workspace_files.rs"]
mod workspace_files;

const PROJECT_PATH: &str = "/workspaces/Shared Project";
const WORKTREE_PATH: &str = "/worktrees/branch";
const CODEX_COMMAND: &str = "'$fixture path/codex' --fixture-arg 'with spaces'";

#[test]
fn test_custom_remote_source_should_keep_its_paths_and_discussions_on_the_source() {
    let profile = TemporaryProfile::new();
    let environment = prepare_launchers(&profile.0);
    let mut app = boot(&profile.0, &environment);
    let executable = profile.0.join("bin").join(if cfg!(windows) {
        "custom-source.exe"
    } else {
        "custom-source"
    });
    let custom = checked(
        &mut app,
        2,
        json!({"type":"sources.create","name":"Custom POSIX","kind":"custom",
        "settings":{"command":format!("\"{}\" 'fixture option'", executable.display()), "hasLocalAccess":false}}),
    );
    assert_eq!(custom["codex"]["status"], "ready");
    assert_eq!(custom["codex"]["version"], "0.148.0");
    let source = custom["id"].as_str().unwrap();
    let project = open_project(&mut app, 3, source, PROJECT_PATH);
    assert_eq!(project["sourceId"], source);
    let conversation = create_thread(&mut app, 4, source, PROJECT_PATH);
    assert!(conversation.starts_with("ssh-second-thread-"));
    let discussion = checked(
        &mut app,
        5,
        json!({"type":"discussions.create","sourceId":source,
        "clientDraftId":"draft:00000000-0000-4000-8000-000000000057"}),
    );
    assert_eq!(discussion["threads"][0]["sourceId"], source);
    assert!(profile.0.join("ssh-second/filesystem/home/fixture/.codex/opencodex-ui/discussions/00000000-0000-4000-8000-000000000057").is_dir());
    rejected(
        &mut app,
        6,
        json!({"type":"projects.pickDirectory","sourceId":source,"mode":"open"}),
        "Enter a path on the selected source",
    );
    rejected(
        &mut app,
        7,
        json!({"type":"sources.resources.read","sourceId":source}),
        "only for local sources",
    );
    app.expect_clean_shutdown();
}

#[test]
fn test_custom_windows_source_should_open_projects_and_preserve_worktree_configuration() {
    let profile = TemporaryProfile::new();
    let environment = prepare_launchers(&profile.0);
    let mut app = boot(&profile.0, &environment);
    let launcher = if cfg!(windows) {
        "custom-source.exe"
    } else {
        "custom-source"
    };
    let executable = profile.0.join("bin").join(launcher);
    let custom = checked(
        &mut app,
        2,
        json!({"type":"sources.create","name":"Custom Windows","kind":"custom",
            "settings":{"command":format!("\"{}\" 'windows fixture'", executable.display()), "hasLocalAccess":false}}),
    );
    assert_eq!(custom["codex"]["status"], "ready", "{custom}");
    let source = custom["id"].as_str().unwrap();
    let primary = r"Z:\workspaces\Shared Project";
    let project = open_project(&mut app, 3, source, primary);
    assert_eq!(project["path"], primary);
    assert_eq!(project["defaultName"], "Shared Project");
    let reopened = open_project(&mut app, 4, source, "z:/workspaces/Shared Project/.");
    assert_eq!(reopened["id"], project["id"]);
    assert_eq!(reopened["path"], primary);

    let status = checked(
        &mut app,
        5,
        json!({"type":"git.status","sourceId":source,"projectPath":primary}),
    );
    assert_eq!(status["branchName"], "fixture-windows");
    let thread = create_thread(&mut app, 6, source, primary);
    assert!(thread.starts_with("custom-windows-thread-"));

    let worktree = r"Z:\worktrees\branch";
    let discovered = checked(
        &mut app,
        7,
        json!({"type":"projectWorkspaces.discover",
        "projectId":project["id"],"sourceId":source}),
    );
    assert_eq!(discovered["workspaces"].as_array().unwrap().len(), 2);
    let alternate = discovered["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["path"] == worktree)
        .unwrap();
    let directory = profile
        .0
        .join("custom-windows/filesystem/worktrees/branch/.codex");
    fs::create_dir(&directory).unwrap();
    let config_file = directory.join("config.toml");
    let original = "# Settings owned by the repository\nmodel = \"fixture\"\n";
    fs::write(&config_file, original).unwrap();

    let created = checked(
        &mut app,
        8,
        json!({"type":"threads.create","sourceId":source,
        "projectPath":worktree,"workspaceId":alternate["id"]}),
    );
    assert_eq!(created["thread"]["projectPath"], worktree);
    assert_eq!(created["thread"]["sourceId"], source);
    let config = fs::read_to_string(config_file).unwrap();
    assert!(config.contains(original.trim_end()));
    assert!(config.contains("default_permissions = \"opencodex-workspace-rust-"));
    app.expect_clean_shutdown();
}

#[test]
fn test_remote_creation_should_recover_only_its_receipted_checkout_after_disconnection() {
    let profile = TemporaryProfile::new();
    let environment = prepare_launchers(&profile.0);
    let mut app = boot(&profile.0, &environment);
    let ssh = create_ssh(&mut app, 2, "first.invalid");
    let source = ssh["id"].as_str().unwrap();
    let project = open_project(&mut app, 3, source, PROJECT_PATH);
    let project_id = &project["id"];
    let create = |path, branch| {
        json!({"type":"projectWorkspaces.create","input":{
        "projectId":project_id,"sourceId":source,"destinationPath":path,"start":{
            "mode":"newBranch","branchName":branch,"startPoint":"HEAD"}}})
    };
    let pending = json!({"type":"projectWorkspaces.creations.list","projectId":project_id});
    let destination = "/worktrees/disconnect after receipt";
    app.request(4, create(destination, "recover-me"));
    let (reply, _) = until_reply(&app, 4);
    assert_eq!(reply["ok"], false, "{reply}");
    let reserved = checked(&mut app, 5, pending.clone());
    assert_eq!(reserved[0]["gitConfirmed"], false);
    assert_eq!(reserved[0]["destinationPath"], destination);
    app.expect_clean_shutdown();

    let mut app = boot(&profile.0, &environment);
    let recovered = checked(
        &mut app,
        6,
        json!({"type":"projectWorkspaces.creations.reconcile","creationId":reserved[0]["id"]}),
    );
    assert_eq!(recovered["id"], reserved[0]["workspaceId"]);
    assert_eq!(recovered["path"], destination);
    assert_eq!(checked(&mut app, 7, pending.clone()), json!([]));

    let unconfirmed = "/worktrees/disconnect without receipt";
    app.request(8, create(unconfirmed, "unknown"));
    let (reply, _) = until_reply(&app, 8);
    assert_eq!(reply["ok"], false, "{reply}");
    let reserved = checked(&mut app, 9, pending.clone());
    checked(
        &mut app,
        10,
        json!({"type":"sourceInstances.start","sourceId":source}),
    );
    app.request(
        11,
        json!({"type":"projectWorkspaces.creations.reconcile","creationId":reserved[0]["id"]}),
    );
    let (reply, _) = until_reply(&app, 11);
    assert_eq!(reply["ok"], false, "{reply}");
    assert_eq!(checked(&mut app, 12, pending), reserved);
    let catalogue = checked(
        &mut app,
        13,
        json!({"type":"projectWorkspaces.list","projectId":project_id}),
    );
    assert!(
        !catalogue
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["path"] == unconfirmed)
    );
    let log = fs::read_to_string(
        profile
            .0
            .join("ssh-first/filesystem/created-worktrees.json"),
    )
    .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&log)
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        2
    );

    if cfg!(windows) {
        let wsl = checked(
            &mut app,
            14,
            json!({"type":"sources.create","kind":"wsl","name":"WSL Fixture",
            "settings":{"distro":"Fixture Linux","codexCommand":CODEX_COMMAND}}),
        );
        let wsl = wsl["id"].as_str().unwrap();
        let project = open_project(&mut app, 15, wsl, PROJECT_PATH);
        let workspace = checked(
            &mut app,
            16,
            json!({"type":"projectWorkspaces.create","input":{
            "projectId":project["id"],"sourceId":wsl,"destinationPath":"/worktrees/wsl fixture",
            "start":{"mode":"detached","startPoint":"HEAD"}}}),
        );
        assert_eq!(workspace["path"], "/worktrees/wsl fixture");
        assert_eq!(workspace["sourceId"], wsl);
        checked(
            &mut app,
            17,
            json!({"type":"projectWorkspaces.move","input":{
            "projectId":project["id"],"sourceId":wsl,"workspaceId":workspace["id"],
            "destinationPath":"/worktrees/wsl moved"}}),
        );
        assert!(
            profile
                .0
                .join("wsl-second/filesystem/worktrees/wsl moved")
                .is_dir()
        );
    }
    app.expect_clean_shutdown();
}

#[test]
fn test_remote_sources_should_keep_projects_history_and_tools_in_their_own_filesystems() {
    let profile = TemporaryProfile::new();
    let environment = prepare_launchers(&profile.0);
    let mut app = boot(&profile.0, &environment);
    let ssh = create_ssh(&mut app, 2, "first.invalid");
    let second = if cfg!(windows) {
        checked(
            &mut app,
            3,
            json!({"type":"sources.create","kind":"wsl","name":"WSL Fixture",
            "settings":{"distro":"Fixture Linux","codexCommand":CODEX_COMMAND}}),
        )
    } else {
        create_ssh(&mut app, 3, "second.invalid")
    };
    assert_eq!(ssh["codex"]["status"], "ready");
    assert_eq!(second["codex"]["status"], "ready");
    let ssh = ssh["id"].as_str().unwrap();
    let second = second["id"].as_str().unwrap();
    let second_label = if cfg!(windows) {
        "wsl-second"
    } else {
        "ssh-second"
    };
    let ssh_project = open_project(&mut app, 4, ssh, PROJECT_PATH);
    let second_project = open_project(&mut app, 5, second, PROJECT_PATH);
    assert_ne!(ssh_project["id"], second_project["id"]);
    assert_eq!(ssh_project["path"], PROJECT_PATH);
    assert_eq!(second_project["path"], PROJECT_PATH);
    rejected(
        &mut app,
        6,
        json!({"type":"projects.open","sourceId":ssh,"projectPath":"C:\\Host\\project"}),
        "absolute POSIX path",
    );
    rejected(
        &mut app,
        7,
        json!({"type":"projects.pickDirectory","sourceId":ssh,"mode":"open"}),
        "path on the WSL or SSH source",
    );

    for (id, source, label) in [(8, ssh, "ssh-first"), (9, second, second_label)] {
        let git = checked(
            &mut app,
            id,
            json!({"type":"git.status","sourceId":source,"projectPath":PROJECT_PATH}),
        );
        assert_eq!(git["branchName"], label);
        let tags = checked(
            &mut app,
            id + 2,
            json!({"type":"git.tags","sourceId":source,"projectPath":PROJECT_PATH}),
        );
        assert_eq!(tags["tags"][0]["name"], label);
    }
    let compose = checked(
        &mut app,
        12,
        json!({"type":"docker.compose.snapshot.read","sourceId":ssh,"projectPath":PROJECT_PATH}),
    );
    assert_eq!(compose["composeFiles"], json!(["compose.yaml"]));
    assert_eq!(compose["services"][0]["name"], "fixture-service");
    let discovered = checked(
        &mut app,
        13,
        json!({"type":"projectWorkspaces.discover","projectId":ssh_project["id"],"sourceId":ssh}),
    );
    let worktree = discovered["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|workspace| workspace["path"] == WORKTREE_PATH)
        .unwrap();
    assert_preparation(&mut app, &profile.0, ssh, &ssh_project, worktree);

    let first = create_thread(&mut app, 14, ssh, PROJECT_PATH);
    let other = create_thread(&mut app, 15, second, PROJECT_PATH);
    assert_ne!(first, other);
    let attachment = json!({"id":"a","kind":"file","name":"test bytes.bin","source":"dataUrl",
        "value":"data:application/octet-stream;base64,AAEAg/8="});
    let turn = send_turn(
        &mut app,
        20,
        json!({"type":"turn.start","threadId":first,
        "sourceId":ssh,"projectPath":PROJECT_PATH,"text":"SSH message","attachments":[attachment]}),
    );
    send_turn(
        &mut app,
        21,
        json!({"type":"turn.start","threadId":other,
        "sourceId":second,"projectPath":PROJECT_PATH,"text":"Second source"}),
    );
    rejected(
        &mut app,
        22,
        json!({"type":"threads.open","threadId":first,"sourceId":second}),
        "persisted association",
    );

    let config_dir = profile
        .0
        .join("ssh-first/filesystem/worktrees/branch/.codex");
    fs::create_dir(&config_dir).unwrap();
    let config = config_dir.join("config.toml");
    fs::write(&config, "# Remote project settings\nmodel = \"fixture\"\n").unwrap();
    checked(
        &mut app,
        23,
        json!({"type":"threads.workspace.select","threadId":first,"workspaceId":worktree["id"]}),
    );
    let settings = fs::read_to_string(&config).unwrap();
    assert!(settings.contains("# Remote project settings\nmodel = \"fixture\""));
    assert!(settings.contains("default_permissions = \"opencodex-workspace-rust-"));
    send_turn(
        &mut app,
        24,
        json!({"type":"turn.start","threadId":first,"sourceId":ssh,"projectPath":WORKTREE_PATH,"text":"In worktree"}),
    );
    let stored = checked(
        &mut app,
        25,
        json!({"type":"threads.open","threadId":first,"sourceId":ssh}),
    );
    assert_eq!(stored["thread"]["projectPath"], WORKTREE_PATH);
    assert_eq!(stored["turns"][0]["id"], turn);
    assert_eq!(stored["turns"][0]["workspaceContext"]["cwd"], PROJECT_PATH);
    assert_eq!(stored["turns"][1]["workspaceContext"]["cwd"], WORKTREE_PATH);
    let file = &stored["turns"][0]["items"][0]["attachments"][0];
    assert_eq!(file["sourceId"], ssh);
    let relative = file["value"]
        .as_str()
        .unwrap()
        .strip_prefix("/home/fixture/.codex/")
        .unwrap();
    let uploaded = profile
        .0
        .join("ssh-first/filesystem/home/fixture/.codex")
        .join(relative);
    assert_eq!(fs::read(uploaded).unwrap(), [0, 1, 0, 131, 255]);

    checked(
        &mut app,
        60,
        json!({"type":"threads.archive","threadId":first}),
    );
    let archived = checked(
        &mut app,
        61,
        json!({"type":"threads.list","sourceId":ssh,"scope":"all","archived":true}),
    );
    assert_eq!(archived[0]["id"], first);
    checked(
        &mut app,
        62,
        json!({"type":"threads.unarchive","threadId":first}),
    );

    checked(
        &mut app,
        26,
        json!({"type":"sourceInstances.stop","sourceId":ssh}),
    );
    let offline = checked(
        &mut app,
        27,
        json!({"type":"threads.open","threadId":first,"sourceId":ssh}),
    );
    assert_eq!(offline["turns"][0]["id"], turn);
    let other = checked(
        &mut app,
        28,
        json!({"type":"threads.open","threadId":other,"sourceId":second}),
    );
    assert_eq!(other["turns"][0]["items"][0]["content"], "Second source");
    app.expect_clean_shutdown();
}

/// Runs a reviewed command on the owning POSIX source even when the daemon's host is Windows.
fn assert_preparation(
    app: &mut Application,
    profile: &Path,
    source: &str,
    project: &Value,
    workspace: &Value,
) {
    let db = Connection::open(profile.join("opencodex-cache/opencodex-cache.sqlite")).unwrap();
    let id = project["id"].as_str().unwrap();
    db.execute("INSERT INTO project_commands(id,project_id,name,command,created_at,updated_at)
        VALUES('prepare-remote',?1,'Preparation','echo fixture preparation','2025-01-01','2025-01-01')", [id]).unwrap();
    db.execute(
        "UPDATE projects SET preferences_json=?1 WHERE id=?2",
        params![
            json!({"workspacePreparation":{"commandId":"prepare-remote"}}).to_string(),
            id
        ],
    )
    .unwrap();
    drop(db);
    let run = checked(
        app,
        50,
        json!({"type":"projectWorkspaces.prepare","input":{
        "projectId":id,"sourceId":source,"workspaceId":workspace["id"],"workspacePath":WORKTREE_PATH,
        "command":{"id":"prepare-remote","name":"Preparation","command":"echo fixture preparation",
            "persistLogs":false,"updatedAt":"2025-01-01","executionMode":"project"}}}),
    );
    assert_eq!(run["status"], "running");
    assert_eq!(run["sourceId"], source);
    checked(
        app,
        51,
        json!({"type":"projectCommands.stop","runId":run["id"]}),
    );
}

#[test]
fn test_source_configuration_should_require_a_valid_launch_and_protect_cached_ownership_on_replacement()
 {
    let profile = TemporaryProfile::new();
    let environment = prepare_launchers(&profile.0);
    let mut app = boot(&profile.0, &environment);
    rejected(
        &mut app,
        2,
        json!({"type":"sources.create","kind":"ssh","name":"Wrong alias",
        "settings":{"host":"-ssh-option","codexCommand":CODEX_COMMAND}}),
        "valid SSH host",
    );
    let windows = create_ssh(&mut app, 3, "windows.invalid");
    assert_eq!(windows["codex"]["status"], "unavailable");
    assert!(
        windows["codex"]["message"]
            .as_str()
            .unwrap()
            .contains("POSIX filesystem")
    );
    let source = create_ssh(&mut app, 4, "first.invalid");
    let source = source["id"].as_str().unwrap();
    let project = open_project(&mut app, 5, source, PROJECT_PATH);
    let thread = create_thread(&mut app, 6, source, PROJECT_PATH);
    let workspace = checked(
        &mut app,
        7,
        json!({"type":"projectWorkspaces.list","projectId":project["id"]}),
    );
    let db = Connection::open(profile.0.join("opencodex-cache/opencodex-cache.sqlite")).unwrap();
    db.execute("INSERT INTO workspace_execution_reservations (id,workspace_id,project_id,source_id,cwd,thread_id,state)
        VALUES ('pending',?1,?2,?3,?4,?5,'preparing')",
        params![workspace[0]["id"].as_str(),project["id"].as_str(),source,PROJECT_PATH,thread]).unwrap();
    rejected(
        &mut app,
        8,
        json!({"type":"sources.update","sourceId":source,"patch":{"settings":{"host":"second.invalid"}}}),
        "Reconcile the source",
    );
    rejected(
        &mut app,
        9,
        json!({"type":"sources.delete","sourceId":source}),
        "Reconcile the source",
    );
    db.execute(
        "DELETE FROM workspace_execution_reservations WHERE id='pending'",
        [],
    )
    .unwrap();
    drop(db);

    let updated = checked(
        &mut app,
        10,
        json!({"type":"sources.update","sourceId":source,"patch":{"settings":{"host":"second.invalid"}}}),
    );
    assert_eq!(updated["id"], source);
    assert_eq!(updated["settings"]["host"], "second.invalid");
    let replacement = open_project(&mut app, 11, source, PROJECT_PATH);
    assert_ne!(replacement["id"], project["id"]);
    let offline = checked(
        &mut app,
        12,
        json!({"type":"threads.readReadonly","threadId":thread}),
    );
    assert!(offline["thread"]["sourceId"].is_null());

    assert_discovered_project(&mut app, &profile.0, source);
    checked(
        &mut app,
        14,
        json!({"type":"sources.delete","sourceId":source}),
    );
    let projects = checked(&mut app, 15, json!({"type":"projects.list"}));
    assert!(
        projects
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["id"] == project["id"] && entry["sourceId"].is_null())
    );
    assert!(
        projects
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["id"] == replacement["id"] && entry["sourceId"].is_null())
    );
    app.expect_clean_shutdown();
}

/// Checks that an explicit sync imports an engine-owned project after replacing a source.
fn assert_discovered_project(app: &mut Application, profile: &Path, source: &str) {
    let transcript = profile.join("ssh-second/transcript.json");
    fs::write(
        &transcript,
        json!([["imported-thread",{"id":"imported-thread","cwd":"/workspaces/Imported",
        "name":"Imported thread","status":{"type":"idle"},"turns":[]}]])
        .to_string(),
    )
    .unwrap();
    checked(
        app,
        40,
        json!({"type":"sourceInstances.restart","sourceId":source}),
    );
    let projects = checked(app, 41, json!({"type":"sources.sync","sourceId":source}));
    assert!(
        projects
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["path"] == "/workspaces/Imported" && entry["sourceId"] == source)
    );
    let indexed = checked(
        app,
        42,
        json!({"type":"threads.open","threadId":"imported-thread","sourceId":source}),
    );
    assert_eq!(indexed["thread"]["id"], "imported-thread");
    assert_eq!(indexed["thread"]["projectPath"], "/workspaces/Imported");
}

/// Installs a hermetic executable stand-in for both host launchers on this test's PATH.
fn prepare_launchers(profile: &Path) -> Vec<(OsString, OsString)> {
    let bin = profile.join("bin");
    fs::create_dir(&bin).unwrap();
    let fixtures =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/application");
    let ssh = bin.join(if cfg!(windows) { "ssh.exe" } else { "ssh" });
    let compiler = std::env::var_os("RUSTC").unwrap_or_else(|| OsString::from("rustc"));
    let compiled = Command::new(compiler)
        .args([
            "--edition=2024",
            "--crate-name",
            "source_launch_fixture",
            "-o",
        ])
        .arg(&ssh)
        .arg(fixtures.join("source-launch.rs"))
        .output()
        .unwrap();
    assert!(
        compiled.status.success(),
        "{}",
        String::from_utf8_lossy(&compiled.stderr)
    );
    if cfg!(windows) {
        fs::copy(&ssh, bin.join("wsl.exe")).unwrap();
    }
    fs::copy(
        &ssh,
        bin.join(if cfg!(windows) {
            "custom-source.exe"
        } else {
            "custom-source"
        }),
    )
    .unwrap();
    for name in [
        "ssh-first",
        "ssh-second",
        "wsl-second",
        "ssh-windows",
        "custom-windows",
    ] {
        let root = profile.join(name).join("filesystem");
        fs::create_dir_all(root.join("workspaces/Shared Project/.git")).unwrap();
        fs::create_dir_all(root.join("workspaces/Imported")).unwrap();
        fs::create_dir_all(root.join("worktrees/branch")).unwrap();
        fs::write(
            root.join("workspaces/Shared Project/compose.yaml"),
            "services: {}\n",
        )
        .unwrap();
    }
    let path = std::env::var_os("PATH").expect("PATH for the Rust and Node fixtures");
    let path =
        std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&path))).unwrap();
    let node = Command::new("node")
        .args(["-p", "process.execPath"])
        .output()
        .unwrap();
    assert!(node.status.success());
    vec![
        ("PATH".into(), path),
        (
            "OPENCODEX_TEST_SOURCE_FIXTURES".into(),
            profile.as_os_str().into(),
        ),
        (
            "OPENCODEX_TEST_CODEX_FIXTURE".into(),
            fixtures.join("native-chat.mjs").into_os_string(),
        ),
        (
            "OPENCODEX_TEST_NODE".into(),
            String::from_utf8_lossy(&node.stdout).trim().into(),
        ),
    ]
}

/// Opens the SQLite profile and native application API without booting unrelated sources.
fn boot(profile: &Path, env: &[(OsString, OsString)]) -> Application {
    let app = Application::spawn_with_env(profile, &[], true, env);
    let frame = app.receive();
    assert_eq!(frame["ok"], true, "{frame}");
    app
}

/// Saves an SSH profile using arguments that must remain distinct on Windows and POSIX hosts.
fn create_ssh(app: &mut Application, id: u64, host: &str) -> Value {
    checked(
        app,
        id,
        json!({"type":"sources.create","name":host,"kind":"ssh","settings":{
        "host":host,"port":2202,"user":"fixture-user","identityFile":"fixture keys/id_ed25519","codexCommand":CODEX_COMMAND}}),
    )
}

/// Registers the actual project path on its configured source.
fn open_project(app: &mut Application, id: u64, source: &str, path: &str) -> Value {
    checked(
        app,
        id,
        json!({"type":"projects.open","sourceId":source,"projectPath":path}),
    )
}

/// Starts a new source-owned conversation and keeps its engine identity.
fn create_thread(app: &mut Application, id: u64, source: &str, path: &str) -> String {
    checked(
        app,
        id,
        json!({"type":"threads.create","sourceId":source,"projectPath":path}),
    )["thread"]["id"]
        .as_str()
        .unwrap()
        .into()
}

/// Extracts an application result after interleaved source events.
fn checked(app: &mut Application, id: u64, request: Value) -> Value {
    app.request(id, request);
    let (reply, _) = until_reply(app, id);
    assert_eq!(reply["ok"], true, "{reply}");
    reply["result"].clone()
}

/// Checks that a denied request cannot silently fall back to another source.
fn rejected(app: &mut Application, id: u64, request: Value, message: &str) {
    app.request(id, request);
    let (reply, _) = until_reply(app, id);
    assert_eq!(reply["ok"], false, "{reply}");
    assert!(reply.to_string().contains(message), "{reply}");
}
