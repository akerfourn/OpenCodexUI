use rusqlite::{Connection, params};
use serde_json::{Value, json};

#[path = "support/application.rs"]
mod application;
#[allow(dead_code)]
#[path = "support/native_chat.rs"]
mod native_chat;

use application::{Application, TemporaryProfile};
use native_chat::{prepare_profile, until_reply};

#[test]
fn test_native_host_actions_should_preserve_source_openers_and_remote_path_boundaries() {
    let profile = TemporaryProfile::new();
    let (source, path) = prepare_profile(&profile.0);
    let sqlite =
        Connection::open(profile.0.join("opencodex-cache/opencodex-cache.sqlite")).unwrap();
    sqlite
        .execute(
            "UPDATE sources SET settings=?1 WHERE id=?2",
            params![
                json!({"openFileCommand":"editor %F %L","openFolderCommand":"editor %D"})
                    .to_string(),
                source
            ],
        )
        .unwrap();
    sqlite.execute("INSERT INTO sources (id,kind,name,settings,created_at,updated_at) VALUES
        ('remote-fixture','ssh','Remote','{\"host\":\"fixture.invalid\"}','2025-01-01','2025-01-01')",[]).unwrap();
    drop(sqlite);
    let mut app = Application::spawn(&profile.0, &[]);
    assert_eq!(app.receive()["ok"], true);

    let opened = host(
        &mut app,
        2,
        json!({"type":"system.openLink","workspaceId":"workspace","href":"src/file.ts:42"}),
    );
    assert_eq!(
        opened["params"],
        json!({"type":"openExternalLink","href":"src/file.ts:42","projectPath":path,
        "command":"editor %F %L","folders":{"mode":"external","command":"editor %D"}})
    );
    acknowledge(&mut app, 2, &opened);
    let terminal = host(
        &mut app,
        3,
        json!({"type":"system.openProjectTerminal","sourceId":source,"projectPath":path}),
    );
    assert_eq!(
        terminal["params"],
        json!({"type":"openProjectTerminal","path":path})
    );
    app.send(json!({"kind":"response","id":terminal["id"],"ok":false,"message":"Fixture terminal unavailable."}));
    let failure = until_reply(&app, 3).0;
    assert_eq!(failure["message"], "Fixture terminal unavailable.");

    let url = host(
        &mut app,
        4,
        json!({"type":"system.openLink","sourceId":"remote-fixture","projectPath":"/remote/checkout","href":"https://example.invalid/fixture"}),
    );
    assert_eq!(
        url["params"],
        json!({"type":"openExternalLink","projectPath":null,"command":null,"href":"https://example.invalid/fixture"})
    );
    acknowledge(&mut app, 4, &url);
    app.request(5,json!({"type":"system.openLinkFolder","sourceId":"remote-fixture","projectPath":"/remote/checkout","href":"nested/file"}));
    assert_eq!(
        until_reply(&app, 5).0["message"],
        "This source's folders are not accessible on the host."
    );
    app.request(6,json!({"type":"system.openLink","sourceId":"remote-fixture","workspaceId":"workspace","href":"file.txt"}));
    assert_eq!(
        until_reply(&app, 6).0["message"],
        "Requested source does not own this checkout."
    );
    app.expect_clean_shutdown();
}

/// Captures the desktop callback without opening a browser, editor, or terminal.
fn host(app: &mut Application, id: u64, request: Value) -> Value {
    app.request(id, request);
    let frame = app.receive();
    assert_eq!(frame["kind"], "request", "{frame}");
    assert_eq!(frame["method"], "host.request");
    assert!(frame["id"].as_u64().unwrap() >= 1u64 << 52);
    frame
}

/// Verifies that a native shell acknowledgement completes the original application request.
fn acknowledge(app: &mut Application, id: u64, host: &Value) {
    app.send(json!({"kind":"response","id":host["id"],"ok":true}));
    let reply = until_reply(app, id).0;
    assert_eq!(reply["result"], json!({"ok":true}));
}
