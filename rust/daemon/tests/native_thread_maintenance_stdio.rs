use std::fs;

use rusqlite::Connection;
use serde_json::{Value, json};

#[path = "support/application.rs"]
mod application;
#[allow(dead_code)]
#[path = "support/native_chat.rs"]
mod native_chat;
use application::{Application, TemporaryProfile};
use native_chat::{prepare_profile, until_reply};

#[test]
fn test_thread_maintenance_should_hold_compaction_until_the_matching_completion() {
    let profile = TemporaryProfile::new();
    let (source, path) = prepare_profile(&profile.0);
    let database =
        Connection::open(profile.0.join("opencodex-cache/opencodex-cache.sqlite")).unwrap();
    let mut app = Application::spawn(&profile.0, &[]);
    let opened = app.receive();
    assert_eq!(opened["result"]["defaultSourceId"], source, "{opened}");
    let (created, _) = send(
        &mut app,
        2,
        json!({"type":"threads.create","sourceId":source,
        "workspaceId":"workspace","projectPath":path}),
    );
    assert_eq!(created["ok"], true, "{created}");
    let id = created["result"]["thread"]["id"].as_str().unwrap();

    let (review, notice) = send(
        &mut app,
        3,
        json!({"type":"thread.review","threadId":id,"projectPath":path}),
    );
    assert_eq!(review["ok"], true, "{review}");
    completed(&app, notice, id, "review-");
    let (review_history, _) = send(
        &mut app,
        30,
        json!({"type":"threads.readReadonly","threadId":id,"sourceId":source}),
    );
    assert_eq!(
        review_history["result"]["turns"][0]["items"][0]["content"],
        "Review findings."
    );
    let (compaction, _) = send(
        &mut app,
        4,
        json!({"type":"thread.compact","threadId":id,"projectPath":path}),
    );
    assert_eq!(compaction["ok"], true, "{compaction}");
    let reservation = database
        .query_row(
            "SELECT operation,acknowledged FROM workspace_execution_reservations
         WHERE thread_id=?1",
            [id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?)),
        )
        .unwrap();
    assert_eq!(reservation, ("compact".into(), true));
    let (blocked, _) = send(&mut app, 5, json!({"type":"threads.archive","threadId":id}));
    assert_eq!(blocked["ok"], false, "{blocked}");

    fs::write(
        profile.0.join("docker-containers.json"),
        json!({"completeCompaction":id}).to_string(),
    )
    .unwrap();
    let (state, notice) = send(
        &mut app,
        6,
        json!({"type":"threads.runtimeStatus.read","threadId":id}),
    );
    assert_eq!(state["result"]["status"], "idle", "{state}");
    completed(&app, notice, id, "compact-");
    let remaining: i64 = database
        .query_row(
            "SELECT COUNT(*) FROM workspace_execution_reservations WHERE thread_id=?1",
            [id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        remaining, 0,
        "matching completion should release the reservation"
    );
    let completed_turns: i64 = database
        .query_row(
            "SELECT COUNT(*) FROM turns WHERE thread_id=?1 AND status='completed'",
            [id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        completed_turns, 2,
        "maintenance should remain in the history"
    );
    app.expect_clean_shutdown();
}

/// Finds the correlated completion even when the engine reports it before the request returns.
fn completed(app: &Application, notices: Vec<Value>, thread: &str, prefix: &str) {
    let matches = |event: &Value| {
        event["type"] == "turn.completed"
            && event["threadId"] == thread
            && event["turnId"]
                .as_str()
                .is_some_and(|id| id.starts_with(prefix))
    };
    if notices.iter().any(matches) {
        return;
    }
    loop {
        if matches(&app.receive()["notice"]["event"]) {
            return;
        }
    }
}

/// Sends one desktop request and keeps the events that arrive before its acknowledgement.
fn send(app: &mut Application, id: u64, request: Value) -> (Value, Vec<Value>) {
    app.request(id, request);
    until_reply(app, id)
}
