use std::fs;

use rusqlite::Connection;
use serde_json::json;

#[path = "support/application.rs"]
mod application;
use application::{Application, TemporaryProfile};
#[path = "support/native_chat.rs"]
#[allow(dead_code)]
mod native_chat;
use native_chat::{prepare_profile, send_turn, until_reply};

#[test]
fn test_native_usage_should_record_a_codex_turn_and_consume_a_fixture_reset_for_its_source() {
    let profile = TemporaryProfile::new();
    let (source, path) = prepare_profile(&profile.0);
    fs::write(
        profile.0.join("docker-containers.json"),
        r#"{"usageHistory":true}"#,
    )
    .unwrap();
    let mut app = Application::spawn(&profile.0, &[]);
    assert_eq!(app.receive()["result"]["defaultSourceId"], source);
    for id in 2..4 {
        app.request(id, json!({"type":"usage.read","sourceId":source}));
        let (response, events) = until_reply(&app, id);
        assert_eq!(
            response["result"]["limits"][0]["primary"]["usedPercent"].as_f64(),
            Some(5.0)
        );
        assert_eq!(events.last().unwrap()["type"], "usage.updated");
    }

    let turn = send_turn(
        &mut app,
        10,
        json!({"type":"turn.start","sourceId":source,
        "projectPath":path,"text":"Exercise usage notifications"}),
    );
    app.request(
        23,
        json!({"type":"usage.reset.consume","sourceId":source,"creditId":"fixture-credit",
        "idempotencyKey":"fixture-attempt"}),
    );
    let (response, events) = until_reply(&app, 23);
    assert_eq!(response["result"], json!({"outcome":"reset"}));
    let refresh = events
        .iter()
        .find(|event| event["type"] == "usage.updated")
        .unwrap();
    assert_eq!(refresh["sourceId"], source);
    assert_eq!(
        refresh["usage"]["limits"][0]["primary"]["usedPercent"].as_f64(),
        Some(2.0)
    );
    app.request(
        24,
        json!({"type":"usage.reset.consume","sourceId":source,"creditId":"fixture-credit",
        "idempotencyKey":"fixture-attempt"}),
    );
    assert_eq!(
        until_reply(&app, 24).0["result"],
        json!({"outcome":"alreadyRedeemed"})
    );

    app.request(
        25,
        json!({"type":"usage.history.read","sourceId":source,
        "from":"2000-01-01T01:00:00+01:00","to":"2099-01-01T00:00:00.000Z","aggregation":"raw"}),
    );
    let response = until_reply(&app, 25).0;
    assert_eq!(response["ok"], true, "{response}");
    let history = &response["result"];
    assert_eq!(history["from"], "2000-01-01T00:00:00.000Z");
    let rate_points = history["rateLimits"][0]["points"].as_array().unwrap();
    assert_eq!(
        rate_points
            .iter()
            .map(|point| point["usedPercent"].as_f64().unwrap())
            .collect::<Vec<_>>(),
        [5.0, 9.0, 2.0]
    );
    assert_eq!(
        history["tokens"].as_array().unwrap().last().unwrap()["cumulative"]["totalTokens"],
        150
    );
    assert_eq!(history["hasPartialTokenData"], true);
    app.expect_clean_shutdown();

    let database =
        Connection::open(profile.0.join("opencodex-cache/opencodex-cache.sqlite")).unwrap();
    let archived_token: String = database
        .query_row(
            "SELECT token_usage_json FROM threads WHERE source_id=?1",
            [&source],
            |row| row.get(0),
        )
        .unwrap();
    let token: serde_json::Value = serde_json::from_str(&archived_token).unwrap();
    assert_eq!(token["turnId"], turn);
    assert_eq!(token["contextWindowTokens"], 150);
    assert_eq!(token["usedPercent"].as_f64(), Some(15.0));
    let reasons = database
        .prepare("SELECT reason FROM usage_rate_limit_snapshots ORDER BY id")
        .unwrap()
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(
        reasons,
        ["request", "accountRateLimitsUpdated", "resetConsume"]
    );
}

#[test]
fn test_native_history_should_keep_old_baselines_and_mark_thread_counter_resets() {
    let profile = TemporaryProfile::new();
    let mut first = Application::spawn(&profile.0, &[]);
    assert_eq!(first.receive()["ok"], true);
    first.expect_clean_shutdown();
    let database =
        Connection::open(profile.0.join("opencodex-cache/opencodex-cache.sqlite")).unwrap();
    for (source, thread, time, count) in [
        ("catalogue", "one", "2026-01-01T00:42:00.000Z", 100),
        ("catalogue", "one", "2026-01-01T01:48:00.000Z", 150),
        ("catalogue", "two", "2026-01-01T01:55:00.000Z", 35),
        ("catalogue", "one", "2026-01-01T02:05:00.000Z", 10),
        ("elsewhere", "one", "2026-01-01T01:47:00.000Z", 30000),
    ] {
        database.execute(
            "INSERT INTO thread_token_usage_snapshots (source_id,thread_id,turn_id,observed_at,
             total_total_tokens,total_input_tokens,total_cached_input_tokens,total_output_tokens,total_reasoning_output_tokens,
             last_total_tokens,last_input_tokens,last_cached_input_tokens,last_output_tokens,last_reasoning_output_tokens)
             VALUES (?1,?2,'turn',?3,?4,?4,0,0,0,0,0,0,0,0)",
            (source,thread,time,count)
        ).unwrap();
    }
    for (time, percent) in [
        ("2026-01-01T00:42:00.000Z", 45),
        ("2026-01-01T01:55:00.000Z", 60),
        ("2026-01-01T02:06:00.000Z", 10),
    ] {
        let payload = json!({"mapped":{"limits":[{"limitId":"codex","limitName":"Codex",
            "primary":{"usedPercent":percent,"remainingPercent":100-percent,"label":"5h"}}]}});
        database.execute(
            "INSERT INTO usage_rate_limit_snapshots (source_id,observed_at,origin,reason,fingerprint,payload_json)
             VALUES ('catalogue',?1,'read','request','historical-fingerprint',?2)",
            (time,payload.to_string())
        ).unwrap();
    }
    let mut app = Application::spawn(&profile.0, &[]);
    assert_eq!(app.receive()["ok"], true);
    app.request(
        2,
        json!({"type":"usage.history.read","sourceId":" catalogue ",
        "from":"2026-01-01T01:45:00.000Z","to":"2026-01-01T03:00:00.000Z","aggregation":"hour"}),
    );
    let result = until_reply(&app, 2).0;
    assert_eq!(result["ok"], true, "{result}");
    let data = &result["result"];
    assert_eq!(data["sourceId"], "catalogue");
    assert_eq!(data["tokens"][0]["observedAt"], "2026-01-01T01:45:00.000Z");
    assert_eq!(data["tokens"][0]["instant"]["totalTokens"], 85);
    assert_eq!(data["tokens"][1]["instant"]["totalTokens"], 10);
    assert_eq!(data["tokens"][1]["cumulative"]["totalTokens"], 95);
    assert_eq!(data["hasPartialTokenData"], true);
    assert_eq!(
        data["rateLimits"][0]["points"][0]["usedPercent"].as_f64(),
        Some(60.0)
    );
    assert_eq!(
        data["rateLimits"][0]["points"][1]["usedPercent"].as_f64(),
        Some(10.0)
    );
    app.expect_clean_shutdown();
}

#[test]
fn test_native_diagnostics_should_correlate_start_steering_and_raw_output_without_persisting_the_trace()
 {
    let profile = TemporaryProfile::new();
    let (source, path) = prepare_profile(&profile.0);
    let mut app = Application::spawn(&profile.0, &[]);
    assert_eq!(app.receive()["result"]["defaultSourceId"], source);
    app.request(
        2,
        json!({"type":"settings.update","patch":{"developerMode":true,"allowTurnSteering":true}}),
    );
    assert_eq!(until_reply(&app, 2).0["ok"], true);

    app.request(3,json!({"type":"turn.start","sourceId":source,"projectPath":path,"text":"Trace fixture 🧪",
        "model":"fixture","attachments":[{"kind":"image","source":"dataUrl","value":"data:image/png;base64,QUJD"}]}));
    let (approval, thread) = loop {
        let frame = app.receive();
        assert_ne!(frame["id"], 3, "{frame}");
        let event = &frame["notice"]["event"];
        if event["type"] == "approval.requested" {
            break (
                event["approval"]["id"].clone(),
                event["approval"]["threadId"].clone(),
            );
        }
    };
    app.request(4,json!({"type":"turn.steer","threadId":thread,"sourceId":source,"turnId":"turn-1","text":"Follow-up"}));
    let (steering, _) = until_reply(&app, 4);
    assert_eq!(steering["result"]["turnId"], "turn-1", "{steering}");
    app.request(
        5,
        json!({"type":"approval.respond","approvalId":approval,"decision":"decline"}),
    );
    let mut received = [false; 3];
    while received.iter().any(|complete| !complete) {
        let frame = app.receive();
        if frame["id"] == 3 {
            assert_eq!(frame["result"]["turnId"], "turn-1", "{frame}");
            received[0] = true;
        }
        if frame["id"] == 5 {
            assert_eq!(frame["ok"], true, "{frame}");
            received[1] = true;
        }
        if frame["notice"]["event"]["type"] == "turn.completed" {
            received[2] = true;
        }
    }

    app.request(6,json!({"type":"threads.turnDiagnostic.read","sourceId":source,"threadId":thread,"turnId":"turn-1"}));
    let diagnostic = until_reply(&app, 6).0["result"].clone();
    assert_eq!(diagnostic["status"], "completed");
    assert_eq!(diagnostic["turnId"], "turn-1");
    assert_eq!(diagnostic["requests"][0]["text"], "Trace fixture 🧪");
    assert_eq!(diagnostic["requests"][0]["input"][1]["type"], "image");
    assert_eq!(
        diagnostic["requests"][0]["input"][1]["valueLength"],
        "data:image/png;base64,QUJD".len()
    );
    assert!(!diagnostic.to_string().contains("QUJD"));
    assert_eq!(diagnostic["requests"][0]["response"]["status"], "succeeded");
    assert_eq!(diagnostic["requests"][1]["requestType"], "turn.steer");
    assert_eq!(diagnostic["requests"][1]["response"]["status"], "succeeded");
    assert_eq!(diagnostic["response"]["outputDeltaCount"], 1);
    assert_eq!(
        diagnostic["response"]["outputLength"],
        "Bonjour depuis Codex".len()
    );
    use sha2::{Digest, Sha256};
    let expected_hash = format!("{:x}", Sha256::digest("Bonjour depuis Codex"));
    assert_eq!(diagnostic["response"]["outputHash"], expected_hash);

    app.request(
        7,
        json!({"type":"threads.eventLog.read","sourceId":source,"threadId":thread}),
    );
    let journal = until_reply(&app, 7).0["result"].clone();
    let entries = journal["entries"].as_array().unwrap();
    assert!(entries.iter().any(
        |entry| entry["stage"] == "received" && entry["eventName"] == "item/agentMessage/delta"
    ));
    assert!(
        entries
            .iter()
            .any(|entry| entry["stage"] == "ui-emitted" && entry["eventName"] == "turn.completed")
    );
    assert!(
        entries
            .iter()
            .any(|entry| entry["stage"] == "client-requested"
                && entry["details"]["attachmentCount"] == 1)
    );
    let metadata = journal.to_string();
    for captured in ["Trace fixture", "Follow-up", "Bonjour depuis Codex", "QUJD"] {
        assert!(!metadata.contains(captured));
    }

    app.request(
        8,
        json!({"type":"threads.eventLog.read","sourceId":"another-source","threadId":thread}),
    );
    assert_eq!(
        until_reply(&app, 8).0["result"],
        json!({"entries":[],"truncated":false})
    );
    app.request(
        9,
        json!({"type":"settings.update","patch":{"developerMode":false}}),
    );
    assert_eq!(until_reply(&app, 9).0["ok"], true);
    app.request(10,json!({"type":"threads.turnDiagnostic.read","sourceId":source,"threadId":thread,"turnId":"turn-1"}));
    assert_eq!(until_reply(&app, 10).0["result"], json!(null));
    app.expect_clean_shutdown();

    let mut reopened = Application::spawn(&profile.0, &[]);
    assert_eq!(reopened.receive()["ok"], true);
    reopened.request(
        11,
        json!({"type":"threads.eventLog.read","sourceId":source,"threadId":thread}),
    );
    assert_eq!(
        until_reply(&reopened, 11).0["result"],
        json!({"entries":[],"truncated":false})
    );
    reopened.expect_clean_shutdown();
}
