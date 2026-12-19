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
fn test_thread_permissions_should_confirm_a_source_scoped_override_and_reject_a_stale_revision() {
    let profile = TemporaryProfile::new();
    let (mut app, identity) = setup(&profile);
    let read = json!({"type":"threadPermissions.read","context":identity});
    let existing = ok(call(&mut app, 3, read.clone()));
    assert_eq!(existing["sourceId"], identity["sourceId"]);
    assert_eq!(existing["threadId"], identity["threadId"]);
    assert_eq!(existing["filesystem"], "workspace-write");
    assert_eq!(existing["networkAccess"], false);
    assert_eq!(existing["canChangeAccess"], true);

    let edit = json!({"type":"threadPermissions.change","context":identity,"revision":existing["revision"],
        "patch":{"filesystem":"read-only","networkAccess":false,"approvalsReviewer":"auto_review"}});
    let changed = ok(call(&mut app, 4, edit.clone()));
    assert_eq!(changed["filesystem"], "read-only");
    assert_eq!(changed["approvalPolicy"], existing["approvalPolicy"]);
    assert_eq!(changed["approvalsReviewer"], "auto_review");
    assert_ne!(changed["revision"], existing["revision"]);
    assert_eq!(ok(call(&mut app, 5, read)), changed);
    refused(call(&mut app, 6, edit), "permissions changed");
    let mut foreign = identity.clone();
    foreign["sourceId"] = json!("different-source");
    let rejected = call(
        &mut app,
        7,
        json!({"type":"threadPermissions.read","context":foreign}),
    );
    assert_eq!(rejected["ok"], false, "{rejected}");
    app.expect_clean_shutdown();
}

#[test]
fn test_thread_permissions_should_keep_a_custom_profile_and_require_confirmation() {
    let profile = TemporaryProfile::new();
    let (mut app, identity) = setup(&profile);
    let fixture = profile.0.join("docker-containers.json");
    fs::write(
        &fixture,
        json!({"currentPermissionProfile":"managed-test-profile"}).to_string(),
    )
    .unwrap();
    let existing = ok(call(
        &mut app,
        3,
        json!({"type":"threadPermissions.read","context":identity}),
    ));
    assert_eq!(existing["canChangeAccess"], false);
    let mut edit = json!({"type":"threadPermissions.change","context":identity,"revision":existing["revision"],
        "patch":{"filesystem":"read-only","approvalsReviewer":"auto_review"}});
    refused(call(&mut app, 4, edit.clone()), "custom access profile");
    let forwarded = profile.0.join("thread-settings-applied.json");
    assert!(
        !forwarded.exists(),
        "unverified access changes must never be dispatched"
    );

    edit["patch"] = json!({"approvalsReviewer":"auto_review"});
    fs::write(&fixture, json!({"currentPermissionProfile":"managed-test-profile","ignoreThreadSettingsUpdate":true}).to_string()).unwrap();
    refused(call(&mut app, 5, edit.clone()), "did not confirm");
    fs::write(
        &fixture,
        json!({"currentPermissionProfile":"managed-test-profile"}).to_string(),
    )
    .unwrap();
    let changed = ok(call(&mut app, 6, edit));
    assert_eq!(changed["approvalsReviewer"], "auto_review");
    assert_eq!(changed["profileId"], "managed-test-profile");
    assert_eq!(changed["filesystem"], existing["filesystem"]);
    let params: Value = serde_json::from_slice(&fs::read(forwarded).unwrap()).unwrap();
    assert_eq!(
        params,
        json!({"threadId":identity["threadId"],"approvalsReviewer":"auto_review"})
    );
    app.expect_clean_shutdown();
}

/// Creates an ordinary source-owned conversation and its persisted workspace with the test engine.
fn setup(profile: &TemporaryProfile) -> (Application, Value) {
    let (source, path) = prepare_profile(&profile.0);
    let mut app = Application::spawn(&profile.0, &[]);
    ok(app.receive());
    let created = ok(call(
        &mut app,
        2,
        json!({"type":"threads.create","sourceId":source,
        "projectPath":path,"workspaceId":"workspace"}),
    ));
    (
        app,
        json!({"threadId":created["thread"]["id"],"sourceId":source}),
    )
}

/// Sends a desktop request and collects its correlated reply.
fn call(app: &mut Application, id: u64, request: Value) -> Value {
    app.request(id, request);
    until_reply(app, id).0
}

/// Extracts the successful response body.
fn ok(frame: Value) -> Value {
    assert_eq!(frame["ok"], true, "{frame}");
    frame["result"].clone()
}

/// Verifies a stable domain error across transports.
fn refused(frame: Value, fragment: &str) {
    assert_eq!(frame["ok"], false, "{frame}");
    assert!(
        frame["message"]
            .as_str()
            .is_some_and(|message| message.contains(fragment)),
        "{frame}"
    );
}
