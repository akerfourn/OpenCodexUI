use std::fs;
use std::path::Path;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use rusqlite::Connection;
use serde_json::{Value, json};

#[path = "support/application.rs"]
mod application;
#[allow(dead_code)]
#[path = "support/native_chat.rs"]
mod native_chat;

use application::{Application, TemporaryProfile};
use native_chat::until_reply;

#[test]
fn test_dictation_should_keep_recordings_isolated_and_return_only_final_user_speech() {
    let profile = TemporaryProfile::new();
    let (mut app, source) = start(&profile);
    scenario(&profile, "ready-before-ack");
    app.call(2, "dictation.transcribe", recording("voice-1", &source));

    let (reply, events) = until_reply(&mut app, 2);

    assert_eq!(reply["ok"], true, "{reply}");
    assert_eq!(reply["result"], "Bonjour la suite");
    assert!(
        events.is_empty(),
        "Dictation published private events: {events:?}"
    );
    let observations = observe(&profile);
    let lengths: Vec<Value> = observations
        .iter()
        .filter(|item| item["stage"] == "audio")
        .map(|item| item["bytes"].clone())
        .collect();
    assert_eq!(lengths, vec![json!(24000), json!(24000), json!(12)]);
    assert_eq!(observations.last().unwrap()["stage"], "closed");
    let database =
        Connection::open(profile.0.join("opencodex-cache/opencodex-cache.sqlite")).unwrap();
    let chat_count: i64 = database
        .query_row("SELECT count(*) FROM threads", [], |row| row.get(0))
        .unwrap();
    assert_eq!(chat_count, 0, "The isolated recording persisted a chat.");
    app.request(3, json!({"type":"models.list"}));
    let models = until_reply(&mut app, 3).0;
    assert_eq!(models["ok"], true, "{models}");
    app.expect_clean_shutdown();
}

#[test]
fn test_dictation_should_propagate_realtime_failure_and_reject_agent_work() {
    let profile = TemporaryProfile::new();
    let (mut app, source) = start(&profile);
    for (id, mode, message) in [
        (2, "start-error", "Fixture Codex requires API key auth."),
        (3, "turn", "attempted to start an agent turn"),
        (4, "tool", "requested an action"),
    ] {
        scenario(&profile, mode);
        app.request(
            id,
            json!({"type":"dictation.transcribe","input":recording("recording",&source)}),
        );
        let (reply, events) = until_reply(&mut app, id);
        assert_eq!(reply["ok"], false, "{reply}");
        assert!(
            reply["message"].as_str().unwrap().contains(message),
            "{reply}"
        );
        assert!(
            events.is_empty(),
            "Dictation leaked a reverse request: {events:?}"
        );
    }
    let mut invalid = recording("recording", &source);
    invalid["audioBase64"] = json!("AA==");
    app.call(5, "dictation.transcribe", invalid);
    let reply = until_reply(&mut app, 5).0;
    assert_eq!(reply["message"], "Invalid PCM audio.");
    let observations = observe(&profile);
    assert!(
        observations
            .iter()
            .any(|item| item["stage"] == "tool-rejected")
    );
    assert!(!observations.iter().any(|item| item["stage"] == "audio"));
    assert_eq!(
        observations
            .iter()
            .filter(|item| item["stage"] == "closed")
            .count(),
        3
    );
    app.expect_clean_shutdown();
}

#[test]
fn test_dictation_should_cancel_matching_startup_and_reap_the_process_on_renderer_or_app_exit() {
    let profile = TemporaryProfile::new();
    let (mut app, source) = start(&profile);
    scenario(&profile, "hold-initialize");
    app.call(2, "dictation.transcribe", recording("keep", &source));
    wait_for_launches(&profile, 1);

    app.call(3, "dictation.cancel", json!("other"));
    assert_eq!(until_reply(&mut app, 3).0["ok"], true);
    app.call(4, "dictation.transcribe", recording("competing", &source));
    assert_eq!(
        until_reply(&mut app, 4).0["message"],
        "Codex dictation is busy."
    );
    app.request(5, json!({"type":"dictation.cancel","sessionId":"keep"}));
    assert_eq!(until_reply(&mut app, 5).0["ok"], true);
    assert_eq!(observe(&profile).last().unwrap()["stage"], "closed");
    assert_eq!(
        until_reply(&mut app, 2).0["message"],
        "Dictation cancelled."
    );

    app.call(6, "dictation.transcribe", recording("reload", &source));
    wait_for_launches(&profile, 2);
    app.call(7, "renderer.reset", Value::Null);
    assert_eq!(until_reply(&mut app, 7).0["ok"], true);
    assert_eq!(
        until_reply(&mut app, 6).0["message"],
        "Dictation cancelled."
    );

    app.call(8, "dictation.transcribe", recording("close", &source));
    wait_for_launches(&profile, 3);
    app.expect_clean_shutdown();
    let observations = observe(&profile);
    assert_eq!(
        observations
            .iter()
            .filter(|item| item["stage"] == "closed")
            .count(),
        3
    );
    assert!(
        !observations
            .iter()
            .any(|item| item["stage"] == "thread" || item["stage"] == "audio")
    );
}

/// Configures a real daemon profile with a deterministic test-only app-server.
fn start(profile: &TemporaryProfile) -> (Application, Value) {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/application/native-dictation.mjs");
    let node = Command::new("node")
        .args(["-p", "process.execPath"])
        .output()
        .unwrap();
    assert!(node.status.success());
    let node = std::str::from_utf8(&node.stdout).unwrap().trim();
    let command = format!(
        "\"{node}\" \"{}\" \"{}\"",
        fixture.display(),
        profile.0.display()
    );
    fs::write(
        profile.0.join("settings.json"),
        json!({"codexCommand":command,
        "dictation":{"enabled":true,"backend":"codex"}})
        .to_string(),
    )
    .unwrap();
    let app = Application::spawn(&profile.0, &[]);
    let opened = app.receive();
    assert_eq!(opened["ok"], true, "{opened}");
    (app, opened["result"]["defaultSourceId"].clone())
}

/// Sends four deterministic PCM16 samples with a valid recording identity.
fn recording(id: &str, source: &Value) -> Value {
    json!({"sessionId":id,"sourceId":source,"backend":"codex","audioBase64":"/f/+/wQABQA=","language":"auto"})
}

/// Chooses an isolated app-server scenario for the next private launch.
fn scenario(profile: &TemporaryProfile, mode: &str) {
    fs::write(
        profile.0.join("dictation-scenario.json"),
        json!(mode).to_string(),
    )
    .unwrap();
}

/// Reads complete metadata records written by the test fixture.
fn observe(profile: &TemporaryProfile) -> Vec<Value> {
    let path = profile.0.join("dictation-observations.jsonl");
    let data = fs::read_to_string(path).unwrap_or_default();
    data.split_inclusive('\n')
        .filter(|line| line.ends_with('\n'))
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

/// Waits for the fixture to receive initialization before interrupting it.
fn wait_for_launches(profile: &TemporaryProfile, expected: usize) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if observe(profile)
            .iter()
            .filter(|item| item["stage"] == "initialize")
            .count()
            == expected
        {
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
    panic!("Private recording {expected} did not reach the engine.");
}
