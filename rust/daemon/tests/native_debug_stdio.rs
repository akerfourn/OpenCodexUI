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
use native_chat::{prepare_profile, until_reply};

#[test]
fn test_debug_preferences_should_import_the_legacy_profile_once_and_preserve_other_settings() {
    let profile = TemporaryProfile::new();
    let context = prepare(&profile);
    let settings_path = profile.0.join("settings.json");
    let mut settings: Value = serde_json::from_slice(&fs::read(&settings_path).unwrap()).unwrap();
    let config = configuration(&context, "launch");
    let legacy = json!({"configurations":[config],"breakpoints":[breakpoint(&context)],"watches":["before"]});
    settings["debug"] = legacy.clone();
    settings["fixtureSetting"] = json!("kept");
    fs::write(&settings_path, settings.to_string()).unwrap();
    let mut app = boot(&profile);

    let snapshot = checked(&mut app, 2, json!({"kind":"snapshot"}));
    assert_eq!(snapshot["preferences"], legacy);
    let changed = checked(
        &mut app,
        3,
        json!({"kind":"watches","expressions":["temp", " temp ","", "other"]}),
    );
    assert_eq!(changed["preferences"]["watches"], json!(["temp", "other"]));
    let removed = checked(
        &mut app,
        4,
        json!({"kind":"deleteConfiguration","id":"fixture"}),
    );
    assert_eq!(removed["preferences"]["configurations"], json!([]));
    app.expect_clean_shutdown();

    let mut persisted: Value = serde_json::from_slice(&fs::read(&settings_path).unwrap()).unwrap();
    assert!(persisted.get("debug").is_none());
    assert_eq!(persisted["fixtureSetting"], "kept");
    persisted["debug"] = legacy;
    fs::write(&settings_path, persisted.to_string()).unwrap();
    let db = Connection::open(profile.0.join("opencodex-cache/opencodex-cache.sqlite")).unwrap();
    assert_eq!(
        db.query_row("SELECT name FROM debug_imports", [], |row| row
            .get::<_, String>(0))
            .unwrap(),
        "settings-json"
    );
    drop(db);
    let mut app = boot(&profile);
    let reopened = checked(&mut app, 2, json!({"kind":"snapshot"}));
    assert_eq!(reopened["preferences"], removed["preferences"]);
    app.expect_clean_shutdown();
}

#[test]
fn test_debug_import_should_read_the_host_workspace_and_reject_a_stale_source_context() {
    let profile = TemporaryProfile::new();
    let context = prepare(&profile);
    let folder = Path::new(context["workspacePath"].as_str().unwrap()).join(".vscode");
    fs::create_dir(&folder).unwrap();
    let content = "{ configurations: [{ name: 'Fixture', type: 'node', request: 'launch', program: 'program.js', preLaunchTask: 'ignored', },], }";
    let file = folder.join("launch.json");
    fs::write(&file, content).unwrap();
    let mut app = boot(&profile);

    let preview = checked(
        &mut app,
        2,
        json!({"kind":"previewImport","context":context}),
    );
    let imported = &preview["entries"][0];
    assert_eq!(imported["configuration"]["program"], "program.js");
    assert_eq!(imported["configuration"]["context"], context);
    assert_eq!(
        imported["issues"],
        json!([{"kind":"ignored","field":"preLaunchTask"}])
    );
    assert_eq!(fs::read_to_string(&file).unwrap(), content);
    let mut other = context.clone();
    other["workspacePath"] = json!(profile.0);
    let rejected = request(&mut app, 3, json!({"kind":"previewImport","context":other}));
    assert_eq!(rejected["ok"], false);
    assert!(
        rejected["message"]
            .as_str()
            .unwrap()
            .contains("Workspace context changed")
    );
    app.expect_clean_shutdown();
}

#[test]
fn test_debug_session_should_route_to_the_target_and_invalidate_old_frame_results() {
    let profile = TemporaryProfile::new();
    let context = prepare(&profile);
    let mut app = boot(&profile);
    checked(
        &mut app,
        2,
        json!({"kind":"saveConfiguration","configuration":configuration(&context,"launch")}),
    );
    checked(
        &mut app,
        3,
        json!({"kind":"breakpoints","context":context,"breakpoints":[breakpoint(&context)]}),
    );
    checked(
        &mut app,
        4,
        json!({"kind":"start","configurationId":"fixture"}),
    );
    let paused = wait_pause(&mut app, 10);
    let id = &paused["id"];
    let epoch = &paused["epoch"];
    assert_eq!(
        paused["breakpoints"][0],
        json!({"id":"initial","adapterId":21,"verified":true,"line":2})
    );
    app.call(100, "activity", Value::Null);
    assert_eq!(
        until_reply(&app, 100).0["result"]["hasActiveDebugger"],
        true
    );
    let frames = checked(
        &mut app,
        101,
        json!({"kind":"stack","sessionId":id,"epoch":epoch,"threadId":1}),
    );
    let source = &frames["stackFrames"][0]["source"];
    assert_eq!(source["sourceReference"], 9);
    let scope = checked(
        &mut app,
        102,
        json!({"kind":"scopes","sessionId":id,"epoch":epoch,"frameId":3}),
    );
    assert_eq!(scope["scopes"][0]["variablesReference"], 11);
    let variables = checked(
        &mut app,
        103,
        json!({"kind":"variables","sessionId":id,"epoch":epoch,"reference":11}),
    );
    assert_eq!(variables["variables"][0]["value"], "42");
    let text = checked(
        &mut app,
        104,
        json!({"kind":"source","sessionId":id,"epoch":epoch,"source":source}),
    );
    assert_eq!(text["content"], "const fixture = 42;\n");
    let evaluated = checked(
        &mut app,
        105,
        json!({"kind":"evaluate","sessionId":id,"epoch":epoch,"frameId":3,"expression":"fixture","context":"repl"}),
    );
    assert_eq!(evaluated["result"], "42");
    let removed = checked(
        &mut app,
        106,
        json!({"kind":"breakpoints","context":context,"breakpoints":[]}),
    );
    assert_eq!(removed["session"]["breakpoints"], json!([]));
    app.request(107,json!({"type":"debug","action":{"kind":"variables","sessionId":id,"epoch":epoch,"reference":11,"start":1}}));
    wait_for_request(&profile, "variables", 2);
    app.request(108,json!({"type":"debug","action":{"kind":"control","sessionId":id,"command":"continue","threadId":1}}));
    let mut checked_stale = false;
    let mut checked_continue = false;
    while !checked_stale || !checked_continue {
        let frame = app.receive();
        if frame["id"] == 107 {
            assert_eq!(frame["ok"], false);
            assert_eq!(
                frame["message"],
                "Debug execution context expired; select the current paused frame."
            );
            checked_stale = true;
        }
        if frame["id"] == 108 {
            assert_eq!(frame["ok"], true, "{frame}");
            assert_eq!(frame["result"]["session"]["state"], "paused");
            assert_eq!(
                frame["result"]["session"]["epoch"].as_u64().unwrap(),
                epoch.as_u64().unwrap() + 2
            );
            checked_continue = true;
        }
    }
    let stopped = checked(&mut app, 109, json!({"kind":"stop","sessionId":id}));
    assert_eq!(stopped["session"]["state"], "terminated");
    let policies = policies(&profile);
    assert_eq!(policies, vec![json!(true), json!(true)]);
    app.expect_clean_shutdown();
}

#[test]
fn test_debug_shutdown_should_detach_an_attached_target_on_both_channels() {
    let profile = TemporaryProfile::new();
    let context = prepare(&profile);
    let mut app = boot(&profile);
    checked(
        &mut app,
        2,
        json!({"kind":"saveConfiguration","configuration":configuration(&context,"attach")}),
    );
    checked(
        &mut app,
        3,
        json!({"kind":"start","configurationId":"fixture"}),
    );
    wait_pause(&mut app, 10);

    app.expect_clean_shutdown();

    assert_eq!(policies(&profile), vec![json!(false), json!(false)]);
}

/// Creates an owned local workspace and a program inside the isolated profile.
fn prepare(profile: &TemporaryProfile) -> Value {
    let (source, path) = prepare_profile(&profile.0);
    fs::write(Path::new(&path).join("program.js"), "const fixture = 42;\n").unwrap();
    json!({"sourceId":source,"projectId":"project","workspaceId":"workspace","workspacePath":path})
}

/// Builds the saved profile using the real desktop contract.
fn configuration(context: &Value, request: &str) -> Value {
    json!({"id":"fixture","name":"Fixture","adapter":"javascript","target":"node","request":request,
        "context":context,"program":"program.js","port":9229})
}

/// Captures a valid source breakpoint under the current workspace path.
fn breakpoint(context: &Value) -> Value {
    json!({"id":"initial","context":context,"path":"program.js","line":2,"enabled":true,"condition":"fixture > 0"})
}

/// Starts the real daemon without its compatibility worker and supplies the isolated adapter.
fn boot(profile: &TemporaryProfile) -> Application {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/application/native-debug-adapter.mjs");
    let node = Command::new("node")
        .args(["-p", "process.execPath"])
        .output()
        .unwrap();
    assert!(node.status.success());
    let executable = std::str::from_utf8(&node.stdout).unwrap().trim();
    let environment = [(
        "OPENCODEX_TEST_DEBUG_EVIDENCE".into(),
        profile.0.join("debug-evidence.jsonl").into_os_string(),
    )];
    let app = Application::spawn_with_options(
        &profile.0,
        &[],
        false,
        &environment,
        json!({"debugAdapterPath":fixture,"debugAdapterExecutable":executable}),
    );
    let opened = app.receive();
    assert_eq!(opened["ok"], true, "{opened}");
    app
}

/// Waits for both DAP channels and the suspension before querying the session.
fn wait_pause(app: &mut Application, start: u64) -> Value {
    for id in start..start + 80 {
        let snapshot = checked(app, id, json!({"kind":"snapshot"}));
        assert_ne!(snapshot["session"]["state"], "failed", "{snapshot}");
        if snapshot["session"]["state"] == "paused"
            && snapshot["session"]["capabilities"]["supportsConfigurationDoneRequest"] == true
        {
            return snapshot["session"].clone();
        }
        thread::sleep(Duration::from_millis(10));
    }
    panic!("Debug session never reported a qualified pause.");
}

/// Sends one renderer request and returns its correlated reply.
fn request(app: &mut Application, id: u64, action: Value) -> Value {
    app.request(id, json!({"type":"debug","action":action}));
    until_reply(app, id).0
}

/// Returns the native action result and includes the frame on failure.
fn checked(app: &mut Application, id: u64, action: Value) -> Value {
    let mut frame = request(app, id, action);
    assert_eq!(frame["ok"], true, "{frame}");
    frame["result"].take()
}

/// Lists adapter diagnostic records without retaining any RPC payloads.
fn evidence(profile: &TemporaryProfile) -> Vec<Value> {
    fs::read_to_string(profile.0.join("debug-evidence.jsonl"))
        .unwrap_or_default()
        .split_inclusive('\n')
        .filter(|line| line.ends_with('\n'))
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

/// Waits for the held target query to enter the fixture before resuming execution.
fn wait_for_request(profile: &TemporaryProfile, command: &str, count: usize) {
    let timeout = Instant::now() + Duration::from_secs(3);
    while Instant::now() < timeout {
        if evidence(profile)
            .iter()
            .filter(|item| item["command"] == command)
            .count()
            >= count
        {
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
    panic!("Fixture did not receive {command} request {count}.");
}

/// Captures the terminate policy independently from process and socket order.
fn policies(profile: &TemporaryProfile) -> Vec<Value> {
    evidence(profile)
        .into_iter()
        .filter(|item| item["command"] == "disconnect-policy")
        .map(|item| item["terminate"].clone())
        .collect()
}
