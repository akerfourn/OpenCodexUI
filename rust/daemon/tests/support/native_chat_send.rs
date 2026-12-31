use std::fs;

use rusqlite::Connection;
use serde_json::{Value, json};

use super::application::{Application, TemporaryProfile};
use super::native_chat::{prepare_profile, send_turn, until_reply};

const START_ID: &str = "00000000-0000-4000-8000-000000000001";
const STEER_ID: &str = "00000000-0000-4000-8000-000000000002";
const NEXT_STEER_ID: &str = "00000000-0000-4000-8000-000000000003";

#[test]
fn test_chat_send_should_replay_start_and_steer_without_duplicating_messages() {
    let profile = TemporaryProfile::new();
    let (source, path) = prepare_profile(&profile.0);
    set_fixture(&profile, json!({"activeTurnSnapshots":true}));
    let mut app = boot(&profile, &source);
    allow_steering(&mut app);

    let start = json!({"type":"turn.start","sourceId":source,"projectPath":path,"threadId":null,
        "text":"Begin","clientRequestId":START_ID});
    app.request(3, start.clone());
    let mut started = Value::Null;
    while started.is_null() {
        let frame = app.receive();
        assert_ne!(
            frame["id"], 3,
            "The fixture still holds the first RPC reply."
        );
        if frame["notice"]["event"]["type"] == "turn.started" {
            started = frame["notice"]["event"].clone();
        }
    }
    let thread = &started["threadId"];
    let turn = &started["turnId"];
    let expected = json!({"threadId":thread,"turnId":turn});
    let (replayed_start, _) = send(&mut app, 4, start.clone());
    assert_eq!(replayed_start["threadId"], *thread);
    assert!(
        replayed_start == expected || replayed_start["status"] == "unconfirmed",
        "The original send is either observed or still awaiting confirmation: {replayed_start}"
    );

    let mut steer = json!({"type":"turn.steer","sourceId":source,"threadId":thread,
        "turnId":turn,"text":"Continue","clientRequestId":STEER_ID});
    assert_eq!(send(&mut app, 5, steer.clone()).0, expected);
    assert_eq!(send(&mut app, 6, steer.clone()).0, expected);
    let original_steer = steer.clone();
    steer["clientRequestId"] = json!(NEXT_STEER_ID);
    let (response, events) = send(&mut app, 7, steer);
    assert_eq!(response, expected);
    let approval = events
        .iter()
        .find(|event| event["type"] == "approval.requested")
        .unwrap();
    let (snapshot, _) = send(
        &mut app,
        8,
        json!({"type":"threads.readActiveTurn","sourceId":source,"threadId":thread}),
    );
    let items = snapshot["turn"]["items"].as_array().unwrap();
    assert_eq!(
        items
            .iter()
            .filter(|item| item["content"] == "Continue")
            .count(),
        2
    );

    app.request(
        9,
        json!({"type":"approval.respond","approvalId":approval["approval"]["id"],"decision":"decline"}),
    );
    let mut replies = [false; 2];
    while replies.contains(&false) {
        let frame = app.receive();
        if frame["id"] == 3 {
            assert_eq!(frame["ok"], true, "{frame}");
            assert_eq!(frame["result"], expected);
            replies[0] = true;
        }
        if frame["id"] == 9 {
            assert_eq!(frame["ok"], true, "{frame}");
            replies[1] = true;
        }
    }
    app.expect_clean_shutdown();

    let mut reopened = boot(&profile, &source);
    assert_eq!(send(&mut reopened, 2, start.clone()).0, expected);
    assert_eq!(send(&mut reopened, 3, original_steer.clone()).0, expected);
    for (index, (field, changed)) in [
        ("text", json!("A different prompt")),
        ("threadId", json!("a-different-thread")),
        ("sourceId", json!("a-different-source")),
    ]
    .into_iter()
    .enumerate()
    {
        let mut conflict = original_steer.clone();
        conflict[field] = changed;
        reopened.request(4 + index as u64, conflict);
        let (rejected, _) = until_reply(&reopened, 4 + index as u64);
        assert_eq!(rejected["ok"], false, "{rejected}");
        assert!(
            rejected["message"]
                .as_str()
                .unwrap()
                .contains("different chat request"),
            "{rejected}"
        );
    }
    reopened.expect_clean_shutdown();
}

#[test]
fn test_chat_send_should_recover_a_lost_start_reply_from_history_after_restart() {
    let profile = TemporaryProfile::new();
    let (source, path) = prepare_profile(&profile.0);
    set_fixture(&profile, json!({"loseStartReply":"correlated"}));
    let mut app = boot(&profile, &source);
    let start = json!({"type":"turn.start","sourceId":source,"projectPath":path,
        "text":"Begin","clientRequestId":START_ID});
    let (pending, _) = send(&mut app, 2, start.clone());
    assert_eq!(
        pending,
        json!({"threadId":"thread-1","status":"unconfirmed"})
    );
    app.expect_clean_shutdown();

    let mut reopened = boot(&profile, &source);
    let (result, _) = send(&mut reopened, 2, start.clone());
    assert_eq!(result, json!({"threadId":"thread-1","turnId":"turn-1"}));
    let (replayed, _) = send(&mut reopened, 3, start);
    assert_eq!(replayed, result);
    let database =
        Connection::open(profile.0.join("opencodex-cache/opencodex-cache.sqlite")).unwrap();
    let reservations: i64 = database
        .query_row(
            "SELECT count(*) FROM workspace_execution_reservations",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        reservations, 0,
        "A correlated terminal turn releases its workspace."
    );
    set_fixture(&profile, json!({}));
    let follow_up = json!({"type":"turn.start","sourceId":source,"projectPath":path,
        "threadId":"thread-1","text":"Follow up"});
    assert_eq!(send_turn(&mut reopened, 4, follow_up), "turn-2");
    reopened.expect_clean_shutdown();
}

#[test]
fn test_chat_send_should_leave_an_unmatched_start_unconfirmed_without_resending() {
    let profile = TemporaryProfile::new();
    let (source, path) = prepare_profile(&profile.0);
    set_fixture(
        &profile,
        json!({"loseStartReply":"same text without correlation"}),
    );
    let mut app = boot(&profile, &source);
    let start = json!({"type":"turn.start","sourceId":source,"projectPath":path,
        "text":"Begin","clientRequestId":START_ID});
    let (pending, _) = send(&mut app, 2, start.clone());
    assert_eq!(
        pending,
        json!({"threadId":"thread-1","status":"unconfirmed"})
    );
    app.expect_clean_shutdown();

    let mut reopened = boot(&profile, &source);
    let (retry, _) = send(&mut reopened, 2, start);
    assert_eq!(retry, pending);
    let transcript: Vec<(String, Value)> =
        serde_json::from_slice(&fs::read(profile.0.join("transcript.json")).unwrap()).unwrap();
    assert_eq!(transcript.len(), 1);
    assert_eq!(transcript[0].1["turns"].as_array().unwrap().len(), 1);
    reopened.expect_clean_shutdown();
}

#[test]
fn test_chat_send_should_recover_a_lost_steer_reply_from_the_expected_turn() {
    let profile = TemporaryProfile::new();
    let (source, path) = prepare_profile(&profile.0);
    set_fixture(&profile, json!({"loseSteerReply":true}));
    let mut app = boot(&profile, &source);
    allow_steering(&mut app);
    app.request(
        3,
        json!({"type":"turn.start","sourceId":source,"projectPath":path,"text":"Begin"}),
    );
    let (thread, turn) = loop {
        let frame = app.receive();
        if frame["notice"]["event"]["type"] == "turn.started" {
            let event = &frame["notice"]["event"];
            break (event["threadId"].clone(), event["turnId"].clone());
        }
    };
    let steer = json!({"type":"turn.steer","sourceId":source,"threadId":thread,
        "turnId":turn,"text":"Continue","clientRequestId":STEER_ID});
    let (pending, _) = send(&mut app, 4, steer.clone());
    assert_eq!(pending, json!({"threadId":thread,"status":"unconfirmed"}));
    app.expect_clean_shutdown();

    let mut reopened = boot(&profile, &source);
    let (result, _) = send(&mut reopened, 2, steer);
    assert_eq!(result, json!({"threadId":thread,"turnId":turn}));
    reopened.expect_clean_shutdown();
}

#[test]
fn test_chat_send_should_replay_a_definitive_codex_rejection() {
    let profile = TemporaryProfile::new();
    let (source, path) = prepare_profile(&profile.0);
    let mut app = boot(&profile, &source);
    allow_steering(&mut app);
    let (created, _) = send(
        &mut app,
        3,
        json!({"type":"threads.create","sourceId":source,"projectPath":path}),
    );
    let steer = json!({"type":"turn.steer","threadId":created["thread"]["id"],
        "turnId":"missing-turn","text":"Continue","clientRequestId":STEER_ID});
    app.request(4, steer.clone());
    let (initial, _) = until_reply(&app, 4);
    assert_eq!(initial["ok"], false, "{initial}");
    assert_eq!(initial["message"], "No matching active fixture turn");
    app.expect_clean_shutdown();

    let mut reopened = boot(&profile, &source);
    reopened.request(2, steer);
    let (replay, _) = until_reply(&reopened, 2);
    assert_eq!(replay["ok"], false, "{replay}");
    assert_eq!(replay["message"], "Codex rejected this chat send.");
    reopened.expect_clean_shutdown();
}

/// Opens the Rust backend on the same persisted profile used by both clients.
fn boot(profile: &TemporaryProfile, source: &str) -> Application {
    let app = Application::spawn_with_startup(&profile.0, &[], true);
    assert_eq!(app.receive()["result"]["defaultSourceId"], source);
    app
}

/// Selects simulated Codex transport behavior for an isolated test.
fn set_fixture(profile: &TemporaryProfile, options: Value) {
    fs::write(
        profile.0.join("docker-containers.json"),
        options.to_string(),
    )
    .unwrap();
}

/// Enables the explicit opt-in required for steer requests.
fn allow_steering(app: &mut Application) {
    send(
        app,
        2,
        json!({"type":"settings.update","patch":{"allowTurnSteering":true}}),
    );
}

/// Checks a normal application reply while preserving notices for the caller.
fn send(app: &mut Application, id: u64, request: Value) -> (Value, Vec<Value>) {
    app.request(id, request);
    let (reply, events) = until_reply(app, id);
    assert_eq!(reply["ok"], true, "{reply}");
    (reply["result"].clone(), events)
}
