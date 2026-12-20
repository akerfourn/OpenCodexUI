use rusqlite::{Connection, params};
use serde_json::{Value, json};

#[path = "support/application.rs"]
mod application;
use application::{Application, TemporaryProfile};

#[test]
fn test_message_rendering_should_preserve_legacy_rows_and_validate_current_owner_when_editing() {
    let profile = TemporaryProfile::new();
    let mut app = Application::spawn(&profile.0, &[]);
    let opened = app.receive();
    assert_eq!(opened["ok"], true, "{opened}");
    let source = "legacy-source";
    let database =
        Connection::open(profile.0.join("opencodex-cache/opencodex-cache.sqlite")).unwrap();
    database
        .execute(
            "INSERT INTO threads(id,source_id,title) VALUES('conversation',?1,'Test')",
            [source],
        )
        .unwrap();
    database
        .execute(
            "INSERT INTO message_rendering(thread_id,source_key,turn_id,item_id,markdown,math)
        VALUES('conversation',?1,'turn','item',0,NULL)",
            params![json!(source).to_string()],
        )
        .unwrap();
    let context = json!({"threadId":"conversation","sourceId":source});
    let read = json!({"type":"messageRendering.read","context":context});
    let mut set = json!({"type":"messageRendering.set","context":context,
        "entry":{"turnId":"turn","itemId":"item","markdown":null,"math":true}});

    let legacy = request(&mut app, 2, read.clone());
    assert_eq!(
        legacy["result"],
        json!([{"turnId":"turn","itemId":"item","markdown":false,"math":null}])
    );
    let edited = request(&mut app, 3, set.clone());
    assert_eq!(edited["ok"], true, "{edited}");
    let updated = request(&mut app, 4, read.clone());
    assert_eq!(updated["result"], json!([set["entry"]]));

    let mut invalid = set.clone();
    invalid["entry"]["math"] = json!(1);
    let refused = request(&mut app, 5, invalid);
    assert_eq!(refused["ok"], false, "non-Boolean values should be refused");
    set["entry"]["math"] = Value::Null;
    let cleared = request(&mut app, 6, set.clone());
    assert_eq!(cleared["ok"], true, "{cleared}");
    assert_eq!(request(&mut app, 7, read)["result"], json!([]));

    database
        .execute(
            "UPDATE threads SET source_id=NULL WHERE id='conversation'",
            [],
        )
        .unwrap();
    set["entry"]["math"] = json!(false);
    let stale = request(&mut app, 8, set.clone());
    assert_eq!(
        stale["ok"], false,
        "a source detached by another instance must be refused"
    );
    set["context"]["sourceId"] = Value::Null;
    let orphan = request(&mut app, 9, set.clone());
    assert_eq!(
        orphan["ok"], true,
        "orphaned conversations still support display preferences: {orphan}"
    );
    app.expect_clean_shutdown();

    let mut reopened = Application::spawn(&profile.0, &[]);
    reopened.receive();
    let persisted = request(
        &mut reopened,
        2,
        json!({"type":"messageRendering.read","context":set["context"]}),
    );
    assert_eq!(persisted["result"], json!([set["entry"]]));
    reopened.expect_clean_shutdown();
}

/// Waits for the requested exchange while ignoring unrelated application notices.
fn request(app: &mut Application, id: u64, message: Value) -> Value {
    app.request(id, message);
    loop {
        let frame = app.receive();
        if frame["id"] == id {
            return frame;
        }
    }
}
