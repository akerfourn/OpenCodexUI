use std::fs;
use std::path::Path;
use std::process::Command;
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
fn test_update_should_serialize_clients_and_restart_only_after_verifying_the_new_cli() {
    let fixture = Fixture::new("hold");
    let (mut owner, source) = fixture.open();
    let (mut second, _) = fixture.open();
    let source = source.as_str().unwrap();
    let release = checked(
        &mut owner,
        2,
        json!({"type":"sources.codexRelease.check","force":false}),
    );
    assert_eq!(release["latestVersion"], "0.170.0");
    let directory = fixture.profile.0.join("project");
    fs::create_dir(&directory).unwrap();
    let project = checked(
        &mut owner,
        3,
        json!({"type":"projects.open","sourceId":source,"projectPath":directory}),
    );
    let catalogue = checked(&mut owner, 4, json!({"type":"sources.list"}));
    assert_eq!(catalogue[0]["codexUpdate"]["updateAvailable"], true);
    checked(
        &mut owner,
        5,
        json!({"type":"sourceInstances.start","sourceId":source}),
    );

    owner.request(
        6,
        json!({"type":"sources.codexUpdate.apply","sourceId":source}),
    );
    loop {
        let notice = owner.receive();
        assert_ne!(notice["id"], 6, "{notice}");
        if notice["notice"]["event"]["snapshot"]["phase"] == "updating" {
            break;
        }
    }
    fixture.wait_for("update-running");
    rejected(
        &mut owner,
        7,
        json!({"type":"sourceInstances.stop","sourceId":source,"force":true}),
        "SOURCE_UPDATING",
    );
    rejected(
        &mut second,
        2,
        json!({"type":"sourceInstances.start","sourceId":source}),
        "SOURCE_UPDATING",
    );
    rejected(
        &mut second,
        3,
        json!({"type":"sources.codexUpdate.apply","sourceId":source}),
        "SOURCE_UPDATING",
    );
    checked(&mut second, 4, json!({"type":"sources.list"}));
    assert!(!fixture.profile.0.join("probe-during-update").exists());
    checked(
        &mut second,
        5,
        json!({"type":"settings.update","patch":{"codexReleaseCheck":{
            "latestVersion":"0.171.0","checkedAt":release["checkedAt"],"error":null
        }}}),
    );

    fs::write(fixture.profile.0.join("continue-update"), "").unwrap();
    let (response, events) = until_reply(&owner, 6);
    assert_eq!(response["ok"], true, "{response}");
    let source_result = &response["result"][0];
    assert_eq!(source_result["id"], source);
    assert_eq!(source_result["codex"]["version"], "0.170.0");
    assert_eq!(source_result["codexUpdate"]["updateAvailable"], true);
    assert_eq!(source_result["codexUpdate"]["latestVersion"], "0.171.0");
    let published = events
        .iter()
        .rfind(|event| event["type"] == "sources.updated")
        .unwrap();
    assert_eq!(published["codexReleaseCheck"]["latestVersion"], "0.171.0");
    assert_eq!(published["sources"], response["result"]);
    assert!(
        events
            .iter()
            .any(|event| event["type"] == "sourceInstances.changed"
                && event["snapshot"]["phase"] == "ready")
    );
    assert_eq!(fixture.lifecycle(), "opened\nclosed\nupdater\nopened\n");
    let projects = checked(&mut owner, 8, json!({"type":"projects.list"}));
    assert_eq!(projects[0]["id"], project["id"]);
    assert_eq!(projects[0]["sourceId"], source);
    second.expect_clean_shutdown();
    owner.expect_clean_shutdown();
}

#[test]
fn test_update_should_resume_after_a_failure_and_keep_a_manually_stopped_source_stopped() {
    let fixture = Fixture::new("failure");
    let (mut app, source) = fixture.open();
    checked(
        &mut app,
        2,
        json!({"type":"sourceInstances.start","sourceId":source}),
    );
    let update = json!({"type":"sources.codexUpdate.apply","sourceId":source});
    rejected(&mut app, 3, update.clone(), "fixture installer error");
    assert_eq!(fixture.lifecycle(), "opened\nclosed\nupdater\nopened\n");

    checked(
        &mut app,
        4,
        json!({"type":"sourceInstances.stop","sourceId":source}),
    );
    fs::write(fixture.profile.0.join("update-mode"), "pinned").unwrap();
    rejected(&mut app, 5, update.clone(), "still reports the old version");
    fs::write(fixture.profile.0.join("update-mode"), "success").unwrap();
    checked(&mut app, 6, update);
    let instances = checked(&mut app, 7, json!({"type":"sourceInstances.list"}));
    assert_eq!(instances[0]["phase"], "stopped");
    assert_eq!(instances[0]["manuallyStopped"], true);
    assert_eq!(fixture.lifecycle().matches("opened\n").count(), 2);
    app.expect_clean_shutdown();
}

#[test]
fn test_update_should_stop_its_installer_and_helper_when_the_daemon_closes() {
    let fixture = Fixture::new("interrupt");
    let (mut app, source) = fixture.open();
    app.request(
        2,
        json!({"type":"sources.codexUpdate.apply","sourceId":source}),
    );
    fixture.wait_for("descendant-heartbeat");
    app.expect_clean_shutdown();
    let heartbeat = fixture.profile.0.join("descendant-heartbeat");
    let last = fs::metadata(&heartbeat).unwrap().len();
    std::thread::sleep(Duration::from_millis(120));
    assert_eq!(
        fs::metadata(heartbeat).unwrap().len(),
        last,
        "installer helper survived shutdown"
    );
    assert_eq!(
        fs::read_to_string(fixture.profile.0.join("installed-version")).unwrap(),
        "0.148.0"
    );
}

struct Fixture {
    profile: TemporaryProfile,
}

impl Fixture {
    /// Builds a standalone-layout fake updater that can only modify its own temporary profile.
    fn new(mode: &str) -> Self {
        let profile = TemporaryProfile::new();
        let code = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures/application/codex-updater.rs");
        let standalone = profile.0.join(".codex/packages/standalone/current");
        fs::create_dir_all(&standalone).unwrap();
        let name = if cfg!(windows) { "codex.exe" } else { "codex" };
        let output = profile.0.join(name);
        let compiler = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
        let compiled = Command::new(compiler)
            .arg("--edition=2024")
            .arg("-o")
            .arg(&output)
            .arg(code)
            .output()
            .unwrap();
        assert!(
            compiled.status.success(),
            "{}",
            String::from_utf8_lossy(&compiled.stderr)
        );
        let executable = standalone.join(name);
        fs::rename(output, &executable).unwrap();
        fs::write(profile.0.join("installed-version"), "0.148.0").unwrap();
        fs::write(profile.0.join("update-mode"), mode).unwrap();
        let db = Connection::open_in_memory().unwrap();
        let now: String = db
            .query_row("SELECT strftime('%Y-%m-%dT%H:%M:%fZ','now')", [], |row| {
                row.get(0)
            })
            .unwrap();
        let settings = json!({"codexCommand":format!("\"{}\" --fixture 'literal option'", executable.display()),
            "codexReleaseCheck":{"latestVersion":"0.170.0","checkedAt":now,"error":null}});
        fs::write(profile.0.join("settings.json"), settings.to_string()).unwrap();
        Self { profile }
    }

    /// Opens a native application connection with only the test updater and its mock app-server.
    fn open(&self) -> (Application, Value) {
        let code = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures/application/native-chat.mjs");
        let node = Command::new("node")
            .args(["-p", "process.execPath"])
            .output()
            .unwrap();
        assert!(node.status.success());
        let environment = [
            (
                "OPENCODEX_TEST_UPDATE_PROFILE".into(),
                self.profile.0.clone().into(),
            ),
            ("OPENCODEX_TEST_CODEX_FIXTURE".into(), code.into()),
            (
                "OPENCODEX_TEST_NODE".into(),
                String::from_utf8(node.stdout).unwrap().trim().into(),
            ),
        ];
        let app = Application::spawn_with_env(&self.profile.0, &[], true, &environment);
        let reply = app.receive();
        assert_eq!(reply["ok"], true, "{reply}");
        (app, reply["result"]["defaultSourceId"].clone())
    }

    /// Waits for evidence produced by the isolated updater rather than guessing its launch time.
    fn wait_for(&self, file: &str) {
        let deadline = Instant::now() + Duration::from_secs(4);
        while !self.profile.0.join(file).exists() {
            assert!(Instant::now() < deadline, "updater did not create {file}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Returns only this fixture's source startup, shutdown and update events.
    fn lifecycle(&self) -> String {
        fs::read_to_string(self.profile.0.join("lifecycle")).unwrap()
    }
}

/// Receives the native response for a successful desktop request.
fn checked(app: &mut Application, id: u64, request: Value) -> Value {
    app.request(id, request);
    let (reply, _) = until_reply(app, id);
    assert_eq!(reply["ok"], true, "{reply}");
    reply["result"].clone()
}

/// Requires the expected error without accepting a compatibility backend fallback.
fn rejected(app: &mut Application, id: u64, request: Value, message: &str) {
    app.request(id, request);
    let (reply, _) = until_reply(app, id);
    assert_eq!(reply["ok"], false, "{reply}");
    assert!(
        reply["message"].as_str().unwrap().contains(message),
        "{reply}"
    );
}
