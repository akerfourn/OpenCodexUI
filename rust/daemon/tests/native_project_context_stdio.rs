use std::fs;
use std::path::Path;

use rusqlite::{Connection, params};
use serde_json::{Value, json};
use toml_edit::Document;

#[path = "support/application.rs"]
mod application;
#[allow(dead_code)]
#[path = "support/native_chat.rs"]
mod native_chat;
use application::{Application, TemporaryProfile};
use native_chat::{prepare_profile, until_reply};

#[test]
fn test_context_sync_should_preserve_user_config_and_use_the_source_profile_for_new_chats() {
    let profile = TemporaryProfile::new();
    let (source, path) = prepare_profile(&profile.0);
    let path = Path::new(&path);
    let shared = profile.0.join("shared notes");
    fs::create_dir(&shared).unwrap();
    fs::create_dir(path.join(".codex")).unwrap();
    let file = path.join(".codex/config.toml");
    fs::write(
        &file,
        "model_verbosity = \"low\"\n\n[features]\n# keep this\nexample = true\n",
    )
    .unwrap();

    let mut app = boot(&profile, &source);
    preferences(&mut app, &shared);
    let sync =
        json!({"type":"projects.context.sync","projectId":"project","workspaceId":"workspace"});
    let project = checked(&mut app, 3, sync.clone());
    assert!(project["preferences"]["context"]["lastSyncedAt"].is_string());
    assert_eq!(project["preferences"]["git"]["syncStrategy"], "merge");
    let contents = fs::read_to_string(&file).unwrap();
    assert!(contents.contains("[features]\n# keep this\nexample = true"));
    let parsed = Document::parse(&contents).unwrap();
    let policy = &parsed["permissions"]["opencodex-context"]["filesystem"];
    assert_eq!(policy[shared.to_str().unwrap()].as_str(), Some("read"));
    assert_eq!(
        policy[shared.join("**").join("*.env").to_str().unwrap()].as_str(),
        Some("deny")
    );
    checked(&mut app, 4, sync);
    assert_eq!(fs::read_to_string(file).unwrap(), contents);
    let chat = checked(
        &mut app,
        5,
        json!({"type":"threads.create","sourceId":source,
        "workspaceId":"workspace","projectPath":path}),
    );
    assert!(chat["thread"]["id"].is_string());
    app.expect_clean_shutdown();
}

#[test]
fn test_worktree_context_should_keep_the_isolated_root_and_reject_overlapping_folders() {
    let profile = TemporaryProfile::new();
    let (source, primary) = prepare_profile(&profile.0);
    let worktree = profile.0.join("worktree");
    let shared = profile.0.join("shared notes");
    for path in [&worktree, &shared] {
        fs::create_dir(path).unwrap();
    }
    let db = Connection::open(profile.0.join("opencodex-cache/opencodex-cache.sqlite")).unwrap();
    db.execute(
        "INSERT INTO project_workspaces(id,project_id,source_id,source_key,path,is_primary)
         VALUES('secondary','project',?1,?1,?2,0)",
        params![source, worktree.to_str()],
    )
    .unwrap();
    let mut app = boot(&profile, &source);
    preferences(&mut app, Path::new(&primary));
    let sync =
        json!({"type":"projects.context.sync","projectId":"project","workspaceId":"secondary"});
    app.request(3, sync.clone());
    let (refused, _) = until_reply(&mut app, 3);
    assert_eq!(refused["ok"], false, "{refused}");
    assert!(refused.to_string().contains("overlaps"), "{refused}");
    assert!(!worktree.join(".codex/config.toml").exists());
    checked(
        &mut app,
        4,
        json!({"type":"projects.preferences.update","projectId":"project",
        "patch":{"context":{"folders":[{"id":"shared","path":shared,"permission":"write","enabled":true}]}}}),
    );
    let project = checked(&mut app, 5, sync);
    assert_eq!(
        project["preferences"]["context"]["lastSyncedAt"],
        Value::Null
    );
    let contents = fs::read_to_string(worktree.join(".codex/config.toml")).unwrap();
    let doc = Document::parse(contents.as_str()).unwrap();
    let id = "opencodex-workspace-rust-secondary";
    assert_eq!(doc["default_permissions"].as_str(), Some(id));
    let policy = &doc["permissions"][id];
    assert_eq!(
        policy["workspace_roots"][worktree.to_str().unwrap()].as_bool(),
        Some(true)
    );
    assert_eq!(
        policy["filesystem"][shared.to_str().unwrap()].as_str(),
        Some("write")
    );
    assert_eq!(policy["network"]["enabled"].as_bool(), Some(false));
    let chat = checked(
        &mut app,
        6,
        json!({"type":"threads.create","sourceId":source,
        "workspaceId":"secondary","projectPath":worktree}),
    );
    assert!(chat["thread"]["id"].is_string());
    app.expect_clean_shutdown();
}

/// Saves a project folder and an independent Git preference through the desktop API.
fn preferences(app: &mut Application, folder: &Path) {
    checked(
        app,
        2,
        json!({"type":"projects.preferences.update","projectId":"project",
        "patch":{"git":{"syncStrategy":"merge"},"context":{"folders":[
            {"id":"shared","path":folder,"permission":"read","envFilePermission":"deny","enabled":true}
        ]}}}),
    );
}

/// Starts a worker-free application with an already initialized test profile.
fn boot(profile: &TemporaryProfile, source: &str) -> Application {
    let app = Application::spawn(&profile.0, &[]);
    let opened = app.receive();
    assert_eq!(opened["result"]["defaultSourceId"], source, "{opened}");
    app
}

/// Returns one confirmed protocol result.
fn checked(app: &mut Application, id: u64, request: Value) -> Value {
    app.request(id, request);
    let (reply, _) = until_reply(app, id);
    assert_eq!(reply["ok"], true, "{reply}");
    reply["result"].clone()
}
