use std::fs;
use std::path::Path;
use std::process::Command;

use rusqlite::{Connection, params};
use serde_json::{Value, json};

use crate::application::Application;

/// Exercises the approval and completion of an isolated turn with a mocked external Codex.
pub fn send_worktree_turn(app: &mut Application, source: &str, path: &Path, thread: &str, id: u64) {
    send_turn(
        app,
        id,
        json!({"type":"turn.start","sourceId":source,"projectPath":path,"threadId":thread,"text":"Worktree"}),
    );
}

/// Sends a composer request and waits for both approval and durable completion.
pub fn send_turn(app: &mut Application, id: u64, request: Value) -> String {
    app.request(id, request);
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
    let mut turn_id = None;
    while !expected.iter().all(|seen| *seen) {
        let frame = app.receive();
        if frame["id"] == id {
            assert_eq!(frame["ok"], true, "{frame}");
            turn_id = frame["result"]["turnId"].as_str().map(str::to_owned);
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
    turn_id.expect("start reply contains the completed turn")
}

/// Creates and inspects a Git repository only inside the isolated test profile.
pub fn git(path: &Path, args: &[&str]) -> String {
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
pub fn prepare_profile(profile: &Path) -> (String, String) {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/application/native-chat.mjs");
    let node = Command::new("node")
        .args(["-p", "process.execPath"])
        .output()
        .unwrap();
    assert!(node.status.success());
    let node = std::str::from_utf8(&node.stdout).unwrap().trim();
    let checked_at: String = Connection::open_in_memory()
        .unwrap()
        .query_row("SELECT strftime('%Y-%m-%dT%H:%M:%fZ','now')", [], |row| {
            row.get(0)
        })
        .unwrap();
    fs::write(
        profile.join("settings.json"),
        json!({"codexCommand": format!("\"{node}\" \"{}\" \"{}\"", fixture.display(), profile.join("transcript.json").display()),
            "codexReleaseCheck":{"latestVersion":"0.148.0","error":null,"checkedAt":checked_at}}).to_string(),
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
pub fn until_reply(app: &Application, id: u64) -> (Value, Vec<Value>) {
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
