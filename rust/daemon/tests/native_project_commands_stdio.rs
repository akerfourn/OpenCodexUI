use std::fs;

use serde_json::{Value, json};

#[path = "support/application.rs"]
mod application;
#[allow(dead_code)]
#[path = "support/native_chat.rs"]
mod native_chat;
use application::{Application, TemporaryProfile};
use native_chat::{prepare_profile, until_reply};

#[test]
fn test_command_groups_should_keep_order_and_memberships_across_a_restart() {
    let profile = TemporaryProfile::new();
    let (source, _) = prepare_profile(&profile.0);
    let mut app = boot(&profile, &source);
    let first = create(&mut app, 2, "Fixture first");
    let second = create(&mut app, 3, "Fixture second");
    checked(
        &mut app,
        4,
        json!({"type":"projectCommands.update","commandId":second["id"],
        "patch":{"name":"Second","executionMode":"parallel","isFavorite":true}}),
    );
    let groups = checked(
        &mut app,
        5,
        json!({"type":"projectCommands.groups.create","projectId":"project","name":" Tools "}),
    );
    assert_eq!(groups, json!(["Tools"]));
    let assigned = checked(
        &mut app,
        6,
        json!({"type":"projectCommands.groups.assign",
        "projectId":"project","commandId":first["id"],"name":"Tools"}),
    );
    assert_eq!(assigned["groupName"], "Tools");
    checked(
        &mut app,
        7,
        json!({"type":"projectCommands.groups.rename","projectId":"project",
        "name":"Tools","newName":"Build"}),
    );
    let sorted = checked(
        &mut app,
        8,
        json!({"type":"projectCommands.reorder","projectId":"project",
        "commandIds":[second["id"],"absent",second["id"]]}),
    );
    assert_eq!(sorted[0]["id"], second["id"]);
    assert_eq!(sorted[0]["executionMode"], "parallel");
    assert_eq!(sorted[0]["isFavorite"], true);
    assert_eq!(sorted[1]["groupName"], "Build");
    app.expect_clean_shutdown();

    let mut restarted = boot(&profile, &source);
    let stored = checked(
        &mut restarted,
        2,
        json!({"type":"projectCommands.list","projectId":"project"}),
    );
    assert_eq!(stored, sorted);
    checked(
        &mut restarted,
        3,
        json!({"type":"projectCommands.groups.delete","projectId":"project","name":"Build"}),
    );
    checked(
        &mut restarted,
        4,
        json!({"type":"projectCommands.delete","commandId":second["id"]}),
    );
    let commands = checked(
        &mut restarted,
        5,
        json!({"type":"projectCommands.list","projectId":"project"}),
    );
    assert_eq!(commands.as_array().unwrap().len(), 1);
    assert_eq!(commands[0]["id"], first["id"]);
    assert_eq!(commands[0]["groupName"], Value::Null);
    restarted.expect_clean_shutdown();
}

#[test]
fn test_command_should_reject_duplicate_runs_and_persist_sanitized_stream_output() {
    let profile = TemporaryProfile::new();
    let (source, path) = prepare_profile(&profile.0);
    let mut app = boot(&profile, &source);
    let definition = create(&mut app, 2, "fixture stream");
    let request = json!({"type":"projectCommands.run","commandId":definition["id"],
        "sourceId":null,"workspaceId":"workspace","projectPath":path});
    let run = checked(&mut app, 3, request.clone());
    assert_eq!(run["sourceId"], source);
    assert_eq!(run["workspaceId"], "workspace");
    app.request(4, request);
    let (duplicate, _) = until_reply(&mut app, 4);
    assert_eq!(duplicate["ok"], false, "{duplicate}");
    assert_eq!(duplicate["message"], "This command is already running.");

    app.request(5, json!({"type":"projectCommands.stop","runId":run["id"]}));
    assert_stopped(&mut app, &run["id"], &[5], "killed");
    let log = fs::read_to_string(run["logPath"].as_str().unwrap()).unwrap();
    assert_eq!(log, "one 🐈\n");
    app.expect_clean_shutdown();
}

#[test]
fn test_command_should_accept_stop_when_the_spawn_acknowledgement_is_pending() {
    let profile = TemporaryProfile::new();
    let (source, path) = prepare_profile(&profile.0);
    let mut app = boot(&profile, &source);
    let definition = create(&mut app, 2, "fixture wait for kill");
    app.request(
        3,
        json!({"type":"projectCommands.run","commandId":definition["id"],
        "sourceId":source,"projectPath":path}),
    );
    let run = loop {
        let frame = app.receive();
        let event = &frame["notice"]["event"];
        assert_ne!(frame["id"], 3, "{frame}");
        if event["type"] == "projectCommand.started" {
            break event["run"].clone();
        }
    };
    assert!(run.get("workspaceId").is_none());
    app.request(4, json!({"type":"projectCommands.stop","runId":run["id"]}));
    assert_stopped(&mut app, &run["id"], &[3, 4], "killed");
    app.expect_clean_shutdown();
}

#[test]
fn test_command_should_release_the_run_when_codex_reports_a_missing_process() {
    let profile = TemporaryProfile::new();
    let (source, path) = prepare_profile(&profile.0);
    let mut app = boot(&profile, &source);
    let definition = create(&mut app, 2, "fixture gone");
    let request = json!({"type":"projectCommands.run","commandId":definition["id"],
        "sourceId":source,"projectPath":path});
    let run = checked(&mut app, 3, request.clone());
    app.request(4, json!({"type":"projectCommands.stop","runId":run["id"]}));
    assert_stopped(&mut app, &run["id"], &[4], "failed");
    let log = fs::read_to_string(run["logPath"].as_str().unwrap()).unwrap();
    assert!(log.contains("[stderr] Codex app-server no longer manages this process"));
    let next = checked(&mut app, 5, request);
    assert_ne!(run["id"], next["id"]);
    app.expect_clean_shutdown();
}

/// Starts a worker-free application with an already initialized test profile.
fn boot(profile: &TemporaryProfile, source: &str) -> Application {
    let app = Application::spawn(&profile.0, &[]);
    let opened = app.receive();
    assert_eq!(opened["result"]["defaultSourceId"], source, "{opened}");
    app
}

/// Creates the same saved definition consumed by the ordinary project command path.
fn create(app: &mut Application, id: u64, script: &str) -> Value {
    checked(
        app,
        id,
        json!({"type":"projectCommands.create","projectId":"project",
        "name":script,"command":script,"executionMode":"project","persistLogs":true}),
    )
}

/// Returns one confirmed protocol result.
fn checked(app: &mut Application, id: u64, request: Value) -> Value {
    app.request(id, request);
    let (reply, _) = until_reply(app, id);
    assert_eq!(reply["ok"], true, "{reply}");
    reply["result"].clone()
}

/// Collects replies and a terminal event even when the process exits before RPC acknowledgement.
fn assert_stopped(app: &mut Application, run: &Value, replies: &[u64], status: &str) {
    let mut pending = replies.to_vec();
    let mut exited = false;
    while !exited || !pending.is_empty() {
        let frame = app.receive();
        if let Some(id) = frame["id"].as_u64()
            && pending.contains(&id)
        {
            assert_eq!(frame["ok"], true, "{frame}");
            pending.retain(|pending_id| *pending_id != id);
        }
        let event = &frame["notice"]["event"];
        if event["type"] == "projectCommand.exited" && event["runId"] == *run {
            assert_eq!(event["status"], status, "{event}");
            exited = true;
        }
    }
}
