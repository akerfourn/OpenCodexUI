use std::fs;
use std::path::Path;

use serde_json::{Value, json};

#[path = "support/application.rs"]
mod application;
#[allow(dead_code)]
#[path = "support/native_chat.rs"]
mod native_chat;
use application::{Application, TemporaryProfile};
use native_chat::{prepare_profile, until_reply};

#[test]
fn test_project_rules_should_wait_for_confirmation_when_the_managed_file_is_edited() {
    let profile = TemporaryProfile::new();
    let (source, path) = prepare_profile(&profile.0);
    let mut app = boot(&profile, &source);
    let first = checked(
        &mut app,
        2,
        json!({"type":"projectRules.list","projectId":"project","workspaceId":"workspace"}),
    );
    assert_eq!(first["status"]["fileStatus"], "notGenerated");
    let rule = create_rule(&mut app, 3);
    assert_eq!(rule["pattern"], json!(["printf"]));
    let apply =
        json!({"type":"projectRules.apply","projectId":"project","workspaceId":"workspace"});
    let result = checked(&mut app, 4, apply.clone());
    assert_eq!(result["applied"], true);
    assert_eq!(result["snapshot"]["status"]["fileStatus"], "synchronized");
    assert_eq!(
        result["snapshot"]["status"]["runtimeState"],
        "restartPending"
    );
    let path = Path::new(&path).join(".codex/rules/opencodex-ui.rules");
    let original = concat!(
        "# This file is managed by OpenCodexUI.\n# Manual edits may be overwritten.\n",
        "# OpenCodexUI rule: Display then ask\nprefix_rule(\n    pattern = [\"printf\"],\n",
        "    decision = \"prompt\",\n    justification = \"Review\",\n)\n"
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), original);
    fs::write(&path, "# manual addition\n").unwrap();

    let result = checked(&mut app, 5, apply.clone());
    assert_eq!(result["requiresConfirmation"], true);
    assert_eq!(result["applied"], false);
    assert_eq!(result["snapshot"]["status"]["fileStatus"], "external");
    assert_eq!(fs::read_to_string(&path).unwrap(), "# manual addition\n");
    let mut forced = apply;
    forced["force"] = json!(true);
    checked(&mut app, 6, forced);
    assert_eq!(fs::read_to_string(&path).unwrap(), original);
    checked(
        &mut app,
        7,
        json!({"type":"projectRules.delete","ruleId":rule["id"]}),
    );
    let next = checked(
        &mut app,
        8,
        json!({"type":"projectRules.list","projectId":"project","workspaceId":"workspace"}),
    );
    assert_eq!(next["status"]["fileStatus"], "pending");
    assert_eq!(next["rules"], json!([]));
    app.expect_clean_shutdown();
}

#[test]
fn test_project_rules_should_check_literal_arguments_and_restart_an_idle_source() {
    let profile = TemporaryProfile::new();
    let (source, path) = prepare_profile(&profile.0);
    let mut app = boot(&profile, &source);
    let rule = create_rule(&mut app, 2);
    let updated = checked(
        &mut app,
        3,
        json!({"type":"projectRules.update","ruleId":rule["id"],
        "patch":{"justification":"  Review  "}}),
    );
    assert_eq!(updated["justification"], "Review");
    checked(
        &mut app,
        4,
        json!({"type":"projectRules.apply","projectId":"project"}),
    );
    let result = checked(
        &mut app,
        5,
        json!({"type":"projectRules.test","projectId":"project",
        "command":r#"printf "a b" '$literal'"#}),
    );
    assert_eq!(result["command"], json!(["printf", "a b", "$literal"]));
    assert_eq!(result["decision"], "prompt");
    assert_eq!(
        result["matchedRules"][0]["matchedPrefix"],
        json!(["printf"])
    );
    assert_eq!(result["parseError"], Value::Null);

    let definition = checked(
        &mut app,
        6,
        json!({"type":"projectCommands.create","projectId":"project",
        "name":"Long fixture","command":"fixture","executionMode":"project","persistLogs":false}),
    );
    let run = checked(
        &mut app,
        7,
        json!({"type":"projectCommands.run","commandId":definition["id"],
        "sourceId":source,"workspaceId":"workspace","projectPath":path}),
    );
    let restart = json!({"type":"projectRules.restart","projectId":"project"});
    app.request(8, restart.clone());
    let (busy, _) = until_reply(&mut app, 8);
    assert_eq!(busy["ok"], false, "{busy}");
    assert!(busy.to_string().contains("managed commands"), "{busy}");
    app.request(9, json!({"type":"projectCommands.stop","runId":run["id"]}));
    let (stop, notices) = until_reply(&mut app, 9);
    assert_eq!(stop["result"]["ok"], true);
    if notices
        .iter()
        .all(|event| event["type"] != "projectCommand.exited")
    {
        loop {
            if app.receive()["notice"]["event"]["type"] == "projectCommand.exited" {
                break;
            }
        }
    }

    app.request(10, restart);
    let (result, events) = until_reply(&mut app, 10);
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!(result["result"]["status"]["runtimeState"], "ready");
    assert!(
        events
            .iter()
            .any(|event| event["type"] == "projectRules.updated"
                && event["snapshot"]["status"]["runtimeState"] == "restarting")
    );
    app.expect_clean_shutdown();
}

/// Starts a worker-free application with an already initialized test profile.
fn boot(profile: &TemporaryProfile, source: &str) -> Application {
    let app = Application::spawn(&profile.0, &[]);
    let opened = app.receive();
    assert_eq!(opened["result"]["defaultSourceId"], source, "{opened}");
    app
}

/// Stores a draft containing a repeated prefix and a multiline label.
fn create_rule(app: &mut Application, id: u64) -> Value {
    checked(
        app,
        id,
        json!({"type":"projectRules.create","projectId":"project","name":"Display\r\nthen ask",
        "pattern":["printf"," printf "],"decision":"prompt","justification":"Review","matchExamples":[],
        "notMatchExamples":[],"enabled":true}),
    )
}

/// Returns one confirmed protocol result.
fn checked(app: &mut Application, id: u64, request: Value) -> Value {
    app.request(id, request);
    let (reply, _) = until_reply(app, id);
    assert_eq!(reply["ok"], true, "{reply}");
    reply["result"].clone()
}
