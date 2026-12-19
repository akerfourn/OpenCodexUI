use std::fs;
use std::path::Path;

use rusqlite::Connection;
use serde_json::{Value, json};

#[path = "support/application.rs"]
mod application;
use application::{Application, TemporaryProfile};

#[test]
fn test_native_logs_should_mix_session_and_persistent_entries_and_retain_saved_history() {
    let profile = TemporaryProfile::new();
    let mut application = Application::spawn(&profile.0, &[]);
    assert_eq!(application.receive()["ok"], true);
    let policies = json!({"info":{"mode":"session","maxEntries":2},"performanceSlowdown":{"mode":"unlimited"}});
    application.request(
        2,
        json!({"type":"settings.update","patch":{"logPolicies":policies}}),
    );
    assert_eq!(reply(&application, 2).0["result"]["logPolicies"], policies);

    let warning = create(
        &mut application,
        3,
        "warning",
        "Durable",
        Some("performanceSlowdown"),
    );
    assert_eq!(warning["storage"], "persistent");
    let first = create(&mut application, 4, "info", "Discarded", None);
    let second = create(&mut application, 5, "info", "Recent", None);
    application.request(
        6,
        json!({"type":"logs.create","logType":"info","message":"Newest"}),
    );
    let (created, events) = reply(&application, 6);
    assert_eq!(created["ok"], true);
    assert_eq!(events[0]["type"], "logs.created");
    assert_eq!(
        events[1],
        json!({"type":"logs.deleted","logId": first["id"]})
    );

    application.request(7, json!({"type":"logs.list","limit":1,"types":["info"]}));
    let first_page = reply(&application, 7).0["result"].clone();
    assert_eq!(first_page["logs"][0]["message"], "Newest");
    assert_eq!(first_page["hasMore"], true);
    let cursor = &first_page["logs"][0];
    application.request(
        8,
        json!({"type":"logs.list","limit":1,"types":["info"],
        "beforeCreatedAt":cursor["createdAt"],"beforeId":cursor["id"]}),
    );
    let second_page = reply(&application, 8).0["result"].clone();
    assert_eq!(second_page["logs"][0]["id"], second["id"]);
    assert_eq!(second_page["hasMore"], false);

    application.request(
        9,
        json!({"type":"settings.update","patch":{"logPolicies":{
            "info":{"mode":"session","maxEntries":0},"performanceSlowdown":{"mode":"unlimited"}
        }}}),
    );
    assert_eq!(reply(&application, 9).0["ok"], false);
    application.request(10, json!({"type":"settings.get"}));
    assert_eq!(reply(&application, 10).0["result"]["logPolicies"], policies);
    application.request(
        11,
        json!({"type":"settings.update","patch":{"logPolicies":{
            "info":{"mode":"disabled"},"performanceSlowdown":{"mode":"session","maxEntries":1}
        }}}),
    );
    assert_eq!(reply(&application, 11).0["ok"], true);
    application.request(12, json!({"type":"logs.list"}));
    let (page, events) = reply(&application, 12);
    assert_eq!(page["result"]["logs"], json!([warning]));
    assert_eq!(
        events
            .iter()
            .filter(|event| event["type"] == "logs.deleted")
            .count(),
        2
    );

    let transient = create(
        &mut application,
        13,
        "warning",
        "Session performance",
        Some("performanceSlowdown"),
    );
    assert_eq!(transient["storage"], "session");
    assert_eq!(
        cache(&profile.0)
            .query_row("SELECT COUNT(*) FROM logs", [], |row| row.get::<_, i64>(0))
            .unwrap(),
        1
    );
    application.expect_clean_shutdown();

    let mut reopened = Application::spawn(&profile.0, &[]);
    assert_eq!(reopened.receive()["ok"], true);
    reopened.request(14, json!({"type":"logs.list"}));
    assert_eq!(reply(&reopened, 14).0["result"]["logs"], json!([warning]));
    reopened.expect_clean_shutdown();
}

#[test]
fn test_native_logs_should_prune_only_retained_policies_and_report_explicit_deletions() {
    let profile = TemporaryProfile::new();
    let mut initial = Application::spawn(&profile.0, &[]);
    assert_eq!(initial.receive()["ok"], true);
    initial.expect_clean_shutdown();
    cache(&profile.0)
        .execute_batch(
            "INSERT INTO logs (id,type,message,created_at,category) VALUES
        ('a','info','An old retained info log','2000-01-01T00:00:00.000Z',NULL),
        ('b','warning','An old performance log','2000-01-01T00:00:00.000Z','performanceSlowdown'),
        ('c','warning','An ordinary warning','2000-01-01T00:00:00.000Z',NULL),
        ('d','info','Current info',strftime('%Y-%m-%dT%H:%M:%fZ','now'),NULL);",
        )
        .unwrap();
    fs::write(profile.0.join("settings.json"), json!({"logPolicies": {
        "info":{"mode":"retained","retentionDays":1},"performanceSlowdown":{"mode":"retained","retentionDays":7}
    }}).to_string()).unwrap();

    let mut app = Application::spawn(&profile.0, &[]);
    assert_eq!(app.receive()["ok"], true);
    app.request(2, json!({"type":"logs.list"}));
    let page = reply(&app, 2).0["result"].clone();
    let ids = page["logs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|log| log["id"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(ids, ["d", "c"]);
    app.request(
        3,
        json!({"type":"logs.clear","mode":"olderThan","amount":1,"unit":"days"}),
    );
    let (response, events) = reply(&app, 3);
    assert_eq!(response["result"], json!({"ok":true}));
    assert_eq!(events, vec![json!({"type":"logs.cleared"})]);
    app.request(4, json!({"type":"logs.delete","logId":"d"}));
    assert_eq!(
        reply(&app, 4).1,
        vec![json!({"type":"logs.deleted","logId":"d"})]
    );
    app.call(
        5,
        "error.report",
        json!({"request":{"type":"files.read","text":"Never retain a request payload"},
        "message":"Fixture host error"}),
    );
    assert_eq!(reply(&app, 5).0["ok"], true);
    app.request(6, json!({"type":"logs.list"}));
    let error = reply(&app, 6).0["result"]["logs"][0].clone();
    assert_eq!(error["message"], "Fixture host error");
    assert_eq!(error["details"]["requestType"], "files.read");
    assert!(!error.to_string().contains("Never retain"));
    app.expect_clean_shutdown();
}

#[test]
fn test_native_logs_should_keep_session_entries_when_the_cache_is_unavailable() {
    let profile = TemporaryProfile::new();
    let directory = profile.0.join("opencodex-cache");
    fs::create_dir(&directory).unwrap();
    Connection::open(directory.join("opencodex-cache.sqlite"))
        .unwrap()
        .execute_batch("CREATE TABLE unrelated (id INTEGER PRIMARY KEY);")
        .unwrap();
    let mut app = Application::spawn(&profile.0, &[]);
    assert_eq!(app.receive()["ok"], true);
    let log = create(&mut app, 2, "info", "Available even offline", None);
    assert_eq!(log["storage"], "session");
    app.request(
        3,
        json!({"type":"logs.create","logType":"error","message":"No persistent cache"}),
    );
    assert_eq!(reply(&app, 3).0["result"], json!({"ok":true}));
    app.request(4, json!({"type":"logs.list"}));
    assert_eq!(reply(&app, 4).0["result"]["logs"], json!([log]));
    app.expect_clean_shutdown();
}

/// Sends one log request and returns its live publication.
fn create(
    app: &mut Application,
    id: u64,
    severity: &str,
    message: &str,
    category: Option<&str>,
) -> Value {
    app.request(id,json!({"type":"logs.create","logType":severity,"message":message,"details":{"marker":"fixture"},
        "category":category}));
    let (response, events) = reply(app, id);
    assert_eq!(response["result"], json!({"ok":true}));
    assert_eq!(events[0]["type"], "logs.created");
    events[0]["log"].clone()
}

/// Reads events preceding one request reply.
fn reply(app: &Application, id: u64) -> (Value, Vec<Value>) {
    let mut events = Vec::new();
    loop {
        let mut frame = app.receive();
        if frame["id"] == id {
            return (frame, events);
        }
        if frame["notice"]["event"].is_object() {
            events.push(frame["notice"]["event"].take());
        }
    }
}

/// Opens the existing cache independently of the daemon.
fn cache(profile: &Path) -> Connection {
    Connection::open(profile.join("opencodex-cache/opencodex-cache.sqlite")).unwrap()
}
