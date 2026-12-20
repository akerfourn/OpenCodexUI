use std::fs;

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
fn test_subagents_should_discover_and_reopen_cached_descendants_with_source_identity() {
    let profile = TemporaryProfile::new();
    let (source, path) = prepare_profile(&profile.0);
    let mut app = Application::spawn(&profile.0, &[]);
    let opened = app.receive();
    assert_eq!(opened["result"]["defaultSourceId"], source, "{opened}");
    let (created, _) = send(
        &mut app,
        2,
        json!({"type":"threads.create","workspaceId":"workspace",
        "sourceId":source,"projectPath":path}),
    );
    let root = created["thread"]["id"].as_str().unwrap();
    let child = format!("{root}/child");
    let leaf = format!("{child}/leaf");
    let fixture = profile.0.join("docker-containers.json");
    fs::write(&fixture, json!({"subAgentsFor":root}).to_string()).unwrap();

    let (_, mut notices) = send(
        &mut app,
        3,
        json!({"type":"threads.runtimeStatus.read","threadId":root}),
    );
    let discovered = loop {
        if let Some(notice) = notices
            .iter()
            .find(|notice| notice["type"] == "thread.discovered")
        {
            break notice["thread"].clone();
        }
        notices.push(app.receive()["notice"]["event"].clone());
    };
    assert_eq!(discovered["id"], child);
    assert_eq!(discovered["sourceId"], source);
    assert_eq!(discovered["parentThreadId"], root);

    let list = json!({"type":"threads.subAgents.list","sourceId":source,"parentThreadId":root});
    let (rows, _) = send(&mut app, 4, list.clone());
    assert_eq!(
        rows.as_array().unwrap().len(),
        2,
        "catalogue should include both pages"
    );
    assert_eq!(rows[1]["id"], leaf);
    assert_eq!(rows[1]["parentThreadId"], child);
    assert_eq!(rows[1]["sourceId"], source);

    let (history, _) = send(
        &mut app,
        5,
        json!({"type":"threads.readReadonly","threadId":leaf,"sourceId":source}),
    );
    assert_eq!(
        history["turns"][0]["items"][0]["content"],
        "Readonly sub-agent result."
    );
    let database =
        Connection::open(profile.0.join("opencodex-cache/opencodex-cache.sqlite")).unwrap();
    let stored: i64 = database
        .query_row(
            "SELECT COUNT(*) FROM turns WHERE thread_id=?",
            [&leaf],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        stored, 1,
        "readonly history should survive loss of the source"
    );

    check_collaboration(&mut app, &database, &source, root, &child);
    fs::write(&fixture, json!({"failSubAgentRead":true}).to_string()).unwrap();
    let (cached, _) = send(&mut app, 8, list);
    assert_eq!(
        cached.as_array().unwrap().len(),
        2,
        "offline list should use SQLite"
    );
    assert_eq!(cached[1]["id"], leaf);
    app.request(
        9,
        json!({"type":"threads.subAgents.list","sourceId":null,"parentThreadId":root}),
    );
    let (incorrect, _) = until_reply(&app, 9);
    assert_eq!(
        incorrect["ok"], false,
        "orphan queries cannot expose another source"
    );
    app.expect_clean_shutdown();
}

#[test]
fn test_subagents_should_read_archived_orphan_descendants_without_crossing_sources() {
    let profile = TemporaryProfile::new();
    let mut app = Application::spawn(&profile.0, &[]);
    app.receive();
    let database =
        Connection::open(profile.0.join("opencodex-cache/opencodex-cache.sqlite")).unwrap();
    database.execute_batch(r#"INSERT INTO threads(id,source_id,parent_thread_id,title,is_archived,sub_agent_source_json) VALUES
        ('root',NULL,'archived','Orphan root',0,NULL),
        ('child',NULL,NULL,'Legacy child',0,'{"parentThreadId":"root"}'),
        ('archived',NULL,'child','Archived grandchild',1,NULL),
        ('foreign','other-source','root','Other source',0,NULL)"#).unwrap();
    let (rows, _) = send(
        &mut app,
        2,
        json!({"type":"threads.subAgents.list","sourceId":null,"parentThreadId":"root"}),
    );
    let ids = rows
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value["id"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        ids,
        ["child", "archived"],
        "cached orphan queries should terminate cycles and exclude foreign rows"
    );
    assert_eq!(rows[1]["isArchived"], true);
    app.expect_clean_shutdown();
}

/// Confirms legacy-compatible structural evidence and precedence for a concrete spawn.
fn check_collaboration(
    app: &mut Application,
    db: &Connection,
    source: &str,
    root: &str,
    child: &str,
) {
    let request =
        json!({"type":"threads.collaboration.list","sourceId":source,"rootThreadId":root});
    let (rows, _) = send(app, 6, request.clone());
    assert_eq!(rows.as_array().unwrap().len(), 2);
    assert_eq!(rows[0]["receiverThreadIds"], json!([child]));
    assert!(rows[0]["id"].as_str().unwrap().ends_with("%2Fchild"));
    assert_eq!(rows[0]["evidence"], json!(["structuralInference"]));
    db.execute("INSERT INTO collaboration_events(id,source_id,thread_id,action,sender_thread_id,
        receiver_thread_ids_json,receiver_agent_paths_json,status,target_agent_statuses_json,evidence_json,first_observed_at,updated_at)
        SELECT 'observed-spawn',source_id,thread_id,action,sender_thread_id,receiver_thread_ids_json,receiver_agent_paths_json,
        status,target_agent_statuses_json,'[\"turnItem\"]',first_observed_at,updated_at FROM collaboration_events WHERE id=?1 AND source_id=?2",
        params![rows[0]["id"].as_str(),source]).unwrap();
    let (reconciled, _) = send(app, 7, request);
    assert_eq!(
        reconciled.as_array().unwrap().len(),
        2,
        "explicit spawn should replace its structural duplicate"
    );
    let child_events = reconciled
        .as_array()
        .unwrap()
        .iter()
        .filter(|event| event["receiverThreadIds"] == json!([child]))
        .map(|event| event["id"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(child_events, ["observed-spawn"]);
}

/// Asserts a successful desktop reply and preserves events arriving before it.
fn send(app: &mut Application, id: u64, request: Value) -> (Value, Vec<Value>) {
    app.request(id, request);
    let (reply, notices) = until_reply(app, id);
    assert_eq!(reply["ok"], true, "{reply}");
    (reply["result"].clone(), notices)
}
