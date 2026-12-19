use serde_json::{Value, json};

#[path = "support/application.rs"]
mod application;
#[allow(dead_code)]
#[path = "support/native_chat.rs"]
mod native_chat;
use application::{Application, TemporaryProfile};
use native_chat::{prepare_profile, until_reply};

#[test]
fn test_thread_goal_should_preserve_source_and_budget_across_edits_and_clear() {
    let profile = TemporaryProfile::new();
    let (source, path) = prepare_profile(&profile.0);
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
    let (rejected, _) = send(
        &mut app,
        3,
        json!({"type":"threads.goal.set","threadId":id,"sourceId":"another","objective":"Wrong source"}),
    );
    assert_eq!(rejected["ok"], false, "{rejected}");
    let (set, events) = send(
        &mut app,
        4,
        json!({"type":"threads.goal.set","threadId":id,"sourceId":source,"objective":"Fixture goal",
            "status":"paused","tokenBudget":100}),
    );
    assert_eq!(set["ok"], true, "{set}");
    assert_eq!(set["result"]["tokenBudget"], 100);
    assert!(
        events
            .iter()
            .any(|event| event["type"] == "thread.goal.updated"
                && event["sourceId"] == source
                && event["threadId"] == id
                && event["goal"] == set["result"])
    );
    let (active, _) = send(
        &mut app,
        5,
        json!({"type":"threads.goal.set","threadId":id,"status":"active"}),
    );
    assert_eq!(active["ok"], true, "{active}");
    assert_eq!(active["result"]["objective"], "Fixture goal");
    assert_eq!(active["result"]["status"], "active");
    assert_eq!(active["result"]["tokenBudget"], 100);
    let (patched, _) = send(
        &mut app,
        6,
        json!({"type":"threads.goal.set","threadId":id,"tokenBudget":null}),
    );
    assert_eq!(patched["ok"], true, "{patched}");
    assert_eq!(patched["result"]["tokenBudget"], Value::Null);
    let (read, _) = send(
        &mut app,
        7,
        json!({"type":"threads.goal.read","threadId":id}),
    );
    assert_eq!(read["result"], patched["result"]);
    let (cleared, events) = send(
        &mut app,
        8,
        json!({"type":"threads.goal.clear","threadId":id}),
    );
    assert_eq!(cleared["result"], json!({"cleared":true}));
    assert!(
        events
            .iter()
            .any(|event| event["type"] == "thread.goal.cleared"
                && event["sourceId"] == source
                && event["threadId"] == id)
    );
    let (empty, _) = send(
        &mut app,
        9,
        json!({"type":"threads.goal.read","threadId":id}),
    );
    assert_eq!(empty["result"], Value::Null);
    app.expect_clean_shutdown();
}

/// Sends one desktop request and keeps the events that arrive before its acknowledgement.
fn send(app: &mut Application, id: u64, request: Value) -> (Value, Vec<Value>) {
    app.request(id, request);
    until_reply(app, id)
}
