use std::fs;

use serde_json::{Value, json};

use super::application::{Application, TemporaryProfile};
use super::native_chat::{prepare_profile, until_reply};

#[test]
fn test_active_turn_snapshot_should_restore_the_chat_while_codex_is_working() {
    let profile = TemporaryProfile::new();
    let (source, path) = prepare_profile(&profile.0);
    fs::write(
        profile.0.join("docker-containers.json"),
        json!({"activeTurnSnapshots":true}).to_string(),
    )
    .unwrap();
    let mut app = Application::spawn_with_startup(&profile.0, &[], true);
    assert_eq!(app.receive()["result"]["defaultSourceId"], source);
    let (_, startup) = request(&mut app, 2, json!({"type":"app.bootstrap"}));
    let bootstrap = startup
        .iter()
        .find(|event| event["type"] == "app.bootstrap")
        .unwrap();
    assert_eq!(bootstrap["backendCapabilities"]["activeTurnSnapshot"], true);
    assert_eq!(bootstrap["backendCapabilities"]["liveThreadReplay"], true);
    assert_eq!(
        bootstrap["backendCapabilities"]["paginatedThreadHistory"],
        true
    );
    request(
        &mut app,
        3,
        json!({"type":"settings.update","patch":{"allowTurnSteering":true}}),
    );
    app.request(
        4,
        json!({"type":"turn.start","sourceId":source,"projectPath":path,"text":"Bonjour"}),
    );
    let (thread, turn) = loop {
        let frame = app.receive();
        assert_ne!(frame["id"], 4, "{frame}");
        let event = &frame["notice"]["event"];
        if event["type"] == "turn.started" {
            break (
                event["threadId"].as_str().unwrap().to_owned(),
                event["turnId"].as_str().unwrap().to_owned(),
            );
        }
    };

    let starting = snapshot(&mut app, 5, &source, &thread);
    assert_eq!(starting["turn"]["id"], turn);
    assert_eq!(starting["turn"]["status"], "inProgress");
    assert!(starting["turn"]["startedAt"].is_string());
    assert_eq!(starting["turn"]["items"].as_array().unwrap().len(), 1);
    assert_eq!(starting["turn"]["items"][0]["content"], "Bonjour");
    assert_eq!(starting["pendingApprovals"], json!([]));

    let steer = json!({"type":"turn.steer","sourceId":source,"threadId":thread,
        "turnId":turn,"text":"Précision"});
    request(&mut app, 6, steer.clone());
    let thinking = snapshot(&mut app, 7, &source, &thread);
    assert_eq!(thinking["turn"]["status"], "inProgress");
    let items = thinking["turn"]["items"].as_array().unwrap();
    assert_eq!(items.len(), 3);
    assert_eq!(items[1]["content"], "Précision");
    assert_eq!(items[2]["kind"], "reasoning");
    assert_eq!(items[2]["summary"], "J’examine le plan.\nJe vérifie ");
    assert_eq!(items[2]["status"], "streaming");
    assert!(
        !thinking
            .to_string()
            .contains("détail interne de la fixture")
    );
    let (_, opening) = request(
        &mut app,
        15,
        json!({"type":"threads.open","sourceId":source,"threadId":thread}),
    );
    let opened = opening
        .iter()
        .find(|event| event["type"] == "thread.opened")
        .unwrap();
    assert_eq!(opened["thread"]["id"], thread);
    assert_eq!(opened["activeSnapshot"], thinking);

    let (_, events) = request(&mut app, 8, steer);
    let approval = &events
        .iter()
        .find(|event| event["type"] == "approval.requested")
        .unwrap()["approval"];
    let answering = snapshot(&mut app, 9, &source, &thread);
    let items = answering["turn"]["items"].as_array().unwrap();
    assert_eq!(answering["turn"]["status"], "inProgress");
    assert_eq!(answering["pendingApprovals"], json!([approval]));
    assert_eq!(
        items[2]["summary"],
        "J’examine le plan.\nJe vérifie le contexte."
    );
    assert_eq!(items[2]["status"], "completed");
    assert!(
        !answering
            .to_string()
            .contains("détail interne de la fixture")
    );
    assert_eq!(items.last().unwrap()["content"], "Début de réponse.");
    assert_eq!(items.last().unwrap()["status"], "streaming");
    let steers: Vec<_> = items
        .iter()
        .filter(|item| item["content"] == "Précision")
        .collect();
    assert_eq!(steers.len(), 2);
    assert_ne!(steers[0]["id"], steers[1]["id"]);
    let replayed = request(
        &mut app,
        16,
        json!({"type":"threads.resumeLive","sourceId":source,"threadId":thread,
            "after":thinking["position"]}),
    )
    .0;
    let live_events: Vec<_> = events
        .iter()
        .filter(|event| event["type"] == "thread.live.updated")
        .collect();
    assert_eq!(replayed, json!({"kind":"replay","events":live_events}));
    assert_eq!(
        live_events.last().unwrap()["position"],
        answering["position"]
    );
    let other = snapshot(&mut app, 10, &source, "another-thread");
    assert_eq!(other["turn"], Value::Null);
    assert_eq!(other["pendingApprovals"], json!([]));
    let refreshed = request(
        &mut app,
        17,
        json!({"type":"threads.resumeLive","sourceId":source,"threadId":thread,
            "after":other["position"]}),
    )
    .0;
    assert_eq!(refreshed["kind"], "snapshot");
    assert!(refreshed["history"]["turns"].is_array());
    assert_eq!(refreshed["snapshot"], answering);
    app.request(11, read_active("different-source", &thread));
    let (rejected, _) = until_reply(&app, 11);
    assert_eq!(rejected["ok"], false, "{rejected}");
    assert!(rejected["message"].as_str().unwrap().contains("source"));

    app.request(
        12,
        json!({"type":"approval.respond","approvalId":approval["id"],"decision":"decline"}),
    );
    let mut seen = [false; 3];
    while !seen.iter().all(|value| *value) {
        let frame = app.receive();
        if frame["id"] == 4 {
            assert_eq!(frame["result"]["turnId"], turn);
            seen[0] = true;
        }
        if frame["id"] == 12 {
            assert_eq!(frame["ok"], true, "{frame}");
            seen[1] = true;
        }
        if frame["notice"]["event"]["type"] == "turn.completed" {
            assert_eq!(frame["notice"]["event"]["turnId"], turn);
            seen[2] = true;
        }
    }
    let finished = snapshot(&mut app, 13, &source, &thread);
    assert_eq!(finished["turn"], Value::Null);
    assert_eq!(finished["pendingApprovals"], json!([]));
    assert_eq!(finished["recentCompletedTurn"]["id"], turn);
    let (page, _) = request(
        &mut app,
        14,
        json!({"type":"threads.readPage","sourceId":source,"threadId":thread}),
    );
    let completed = &page["turns"][0];
    assert_eq!(completed["id"], turn);
    assert_eq!(completed["status"], "completed");
    assert_eq!(
        completed["items"].as_array().unwrap().last().unwrap()["content"],
        "Début de réponse. Suite finale."
    );
    app.expect_clean_shutdown();
}

/// Requests the tour's current state without selecting it in another client.
fn snapshot(app: &mut Application, id: u64, source: &str, thread: &str) -> Value {
    request(app, id, read_active(source, thread)).0
}

/// Uses the same explicit conversation identity as the paginated history request.
fn read_active(source: &str, thread: &str) -> Value {
    json!({"type":"threads.readActiveTurn","sourceId":source,"threadId":thread})
}

/// Asserts a successful response and preserves notices for boundary assertions.
fn request(app: &mut Application, id: u64, payload: Value) -> (Value, Vec<Value>) {
    app.request(id, payload);
    let (mut reply, events) = until_reply(app, id);
    assert_eq!(reply["ok"], true, "{reply}");
    (reply["result"].take(), events)
}
