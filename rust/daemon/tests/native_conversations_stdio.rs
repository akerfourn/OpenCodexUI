use std::fs;
use std::path::Path;

use rusqlite::{Connection, params};
use serde_json::{Value, json};

#[path = "support/application.rs"]
mod application;
#[path = "support/native_chat.rs"]
mod native_chat;
use application::{Application, TemporaryProfile};
use native_chat::{git, prepare_profile, send_turn, send_worktree_turn, until_reply};

const THREAD: &str = "thread-1";

#[test]
fn test_paginated_history_should_keep_older_cursors_independent_across_desktops() {
    let profile = TemporaryProfile::new();
    let (source, path) = prepare_profile(&profile.0);
    seed_history(&profile, &path);
    let mut first = boot(&profile, &source);
    let mut second = boot(&profile, &source);
    let request = json!({"type":"threads.open","threadId":THREAD,"sourceId":source});
    for app in [&mut first, &mut second] {
        let opened = checked(app, 3, request.clone());
        assert_range(&opened, 26, 45);
        assert_eq!(opened["turns"][0]["items"][0]["content"], "Question 26");
    }
    let older = json!({"type":"threads.loadOlder","threadId":THREAD});
    for app in [&mut first, &mut second] {
        let page = checked(app, 4, older.clone());
        assert_range(&page, 6, 25);
        assert_eq!(page["hasMoreOlderMessages"], true);
    }
    let readonly = checked(
        &mut first,
        5,
        json!({"type":"threads.readReadonly","threadId":THREAD,"sourceId":source}),
    );
    assert_range(&readonly, 6, 45);
    let last = checked(&mut first, 6, older);
    assert_range(&last, 1, 5);
    assert_eq!(last["hasMoreOlderMessages"], false);
    assert_eq!(
        count(&profile, "SELECT COUNT(*) FROM turns WHERE thread_id=?"),
        45
    );
    first.expect_clean_shutdown();
    second.expect_clean_shutdown();
}

#[test]
fn test_read_page_should_keep_two_readers_independent_in_one_daemon() {
    let profile = TemporaryProfile::new();
    let (source, path) = prepare_profile(&profile.0);
    seed_history(&profile, &path);
    let mut app = boot(&profile, &source);
    let opened = checked(
        &mut app,
        3,
        json!({"type":"threads.open","threadId":THREAD,"sourceId":source}),
    );
    assert_range(&opened, 26, 45);

    let first = read_page(&mut app, 4, &source, &Value::Null);
    assert_range(&first, 26, 45);
    assert_eq!(first["turns"][0]["items"][0]["content"], "Question 26");
    let first_older = read_page(&mut app, 5, &source, &first["nextCursor"]);
    assert_range(&first_older, 6, 25);

    let second = read_page(&mut app, 6, &source, &Value::Null);
    assert_range(&second, 26, 45);
    rejected(
        &mut app,
        7,
        json!({"type":"threads.readPage","sourceId":source,"threadId":"another-thread",
            "cursor":second["nextCursor"]}),
        "history cursor",
    );
    let first_last = read_page(&mut app, 8, &source, &first_older["nextCursor"]);
    assert_range(&first_last, 1, 5);
    assert_eq!(first_last["nextCursor"], Value::Null);
    let second_older = read_page(&mut app, 9, &source, &second["nextCursor"]);
    assert_range(&second_older, 6, 25);
    let retried = read_page(&mut app, 10, &source, &second["nextCursor"]);
    assert_eq!(retried["turns"], second_older["turns"]);

    let desktop_older = checked(
        &mut app,
        11,
        json!({"type":"threads.loadOlder","threadId":THREAD}),
    );
    assert_range(&desktop_older, 6, 25);
    app.expect_clean_shutdown();
}

#[test]
fn test_read_page_should_continue_from_cache_when_the_source_is_stopped() {
    let profile = TemporaryProfile::new();
    let (source, path) = prepare_profile(&profile.0);
    seed_history(&profile, &path);
    let mut app = boot(&profile, &source);
    let latest = read_page(&mut app, 3, &source, &Value::Null);
    let older = read_page(&mut app, 4, &source, &latest["nextCursor"]);
    let first = read_page(&mut app, 5, &source, &older["nextCursor"]);
    assert_range(&first, 1, 5);
    checked(
        &mut app,
        6,
        json!({"type":"sourceInstances.stop","sourceId":source}),
    );

    let resumed = read_page(&mut app, 7, &source, &latest["nextCursor"]);
    assert_range(&resumed, 6, 25);
    let latest_cached = read_page(&mut app, 8, &source, &Value::Null);
    assert_range(&latest_cached, 26, 45);
    let older_cached = read_page(&mut app, 9, &source, &latest_cached["nextCursor"]);
    assert_eq!(older_cached["turns"], resumed["turns"]);
    let first_cached = read_page(&mut app, 10, &source, &older_cached["nextCursor"]);
    assert_range(&first_cached, 1, 5);
    assert_eq!(first_cached["nextCursor"], Value::Null);
    app.expect_clean_shutdown();
}

#[test]
fn test_read_page_should_reject_a_cursor_when_the_conversation_is_deleted() {
    let profile = TemporaryProfile::new();
    let (source, path) = prepare_profile(&profile.0);
    seed_history(&profile, &path);
    let mut app = boot(&profile, &source);
    let latest = read_page(&mut app, 3, &source, &Value::Null);

    checked(
        &mut app,
        4,
        json!({"type":"threads.delete","threadId":THREAD}),
    );
    rejected(
        &mut app,
        5,
        json!({"type":"threads.readPage","sourceId":source,"threadId":THREAD,
            "cursor":latest["nextCursor"]}),
        "history cursor",
    );
    app.expect_clean_shutdown();
}

#[test]
fn test_catalog_should_recover_archive_and_require_positive_deletion_acknowledgement() {
    let profile = TemporaryProfile::new();
    let (source, path) = prepare_profile(&profile.0);
    seed_history(&profile, &path);
    let mut app = boot(&profile, &source);
    let listed = checked(
        &mut app,
        3,
        json!({"type":"threads.list","scope":"all","sourceId":source}),
    );
    assert_eq!(listed[0]["id"], THREAD);
    checked(
        &mut app,
        4,
        json!({"type":"threads.rename","threadId":THREAD,"name":"Titre conservé"}),
    );
    checked(
        &mut app,
        5,
        json!({"type":"threads.open","threadId":THREAD}),
    );
    let settings = profile.0.join("docker-containers.json");
    fs::write(&settings, json!({"failArchiveReply":true}).to_string()).unwrap();
    rejected(
        &mut app,
        6,
        json!({"type":"threads.archive","threadId":THREAD}),
        "lost archive",
    );
    assert_eq!(
        count(&profile, "SELECT COUNT(*) FROM turns WHERE thread_id=?"),
        20
    );
    assert_eq!(
        count(&profile, "SELECT is_archived FROM threads WHERE id=?"),
        0
    );
    app.expect_clean_shutdown();

    fs::write(
        &settings,
        json!({"threadReadCwd":"/stale-catalogue-path","archivedThreadCwd":"/unrelated-workspace"})
            .to_string(),
    )
    .unwrap();
    let mut app = boot(&profile, &source);
    rejected(
        &mut app,
        7,
        json!({"type":"threads.recover","threadId":THREAD}),
        "verify its workspace",
    );
    assert_eq!(
        count(&profile, "SELECT is_archived FROM threads WHERE id=?"),
        0
    );
    fs::write(
        &settings,
        json!({"threadReadCwd":"/stale-catalogue-path"}).to_string(),
    )
    .unwrap();
    checked(
        &mut app,
        8,
        json!({"type":"threads.recover","threadId":THREAD}),
    );
    let archives = checked(
        &mut app,
        9,
        json!({"type":"threads.list","scope":"all","sourceId":source,"archived":true}),
    );
    assert_eq!(archives[0]["customTitle"], "Titre conservé");
    assert_eq!(archives[0]["isArchived"], true);
    checked(
        &mut app,
        10,
        json!({"type":"threads.unarchive","threadId":THREAD}),
    );
    assert_eq!(
        count(&profile, "SELECT is_archived FROM threads WHERE id=?"),
        0
    );

    fs::write(&settings, json!({"failDeleteReply":true}).to_string()).unwrap();
    rejected(
        &mut app,
        11,
        json!({"type":"threads.delete","threadId":THREAD}),
        "lost delete",
    );
    rejected(
        &mut app,
        12,
        json!({"type":"threads.recover","threadId":THREAD}),
        "not acknowledged",
    );
    assert_eq!(
        count(&profile, "SELECT COUNT(*) FROM turns WHERE thread_id=?"),
        20
    );
    let db = open_cache(&profile);
    db.execute("UPDATE workspace_execution_reservations SET acknowledged=1 WHERE thread_id=? AND operation='delete'",
        [THREAD]).unwrap();
    checked(
        &mut app,
        13,
        json!({"type":"threads.recover","threadId":THREAD}),
    );
    assert_eq!(
        count(&profile, "SELECT COUNT(*) FROM threads WHERE id=?"),
        0
    );
    assert_eq!(
        count(&profile, "SELECT COUNT(*) FROM turns WHERE thread_id=?"),
        0
    );
    app.expect_clean_shutdown();
}

#[test]
fn test_edit_should_preserve_retained_history_after_a_lost_paginated_revert_reply() {
    let profile = TemporaryProfile::new();
    let (source, path) = prepare_profile(&profile.0);
    seed_history(&profile, &path);
    let mut app = boot(&profile, &source);
    let request = json!({"type":"threads.open","threadId":THREAD,"sourceId":source});
    checked(&mut app, 3, request.clone());
    let mut edit = json!({"type":"turn.editLast","threadId":THREAD,"sourceId":source,
        "projectPath":path,"text":"Replacement","expectedTurnId":"history-44"});
    rejected(&mut app, 4, edit.clone(), "last turn changed");
    assert_range(&checked(&mut app, 5, request.clone()), 26, 45);
    let db = open_cache(&profile);
    for turn in ["history-44", "history-45"] {
        db.execute("INSERT INTO turn_workspace_contexts(source_id,thread_id,turn_id,project_id,workspace_id,cwd)
            VALUES(?, 'thread-1', ?, 'project','workspace', ?)", params![source,turn,path]).unwrap();
    }

    let settings = profile.0.join("docker-containers.json");
    fs::write(&settings, json!({"failRollbackReply":true}).to_string()).unwrap();
    edit["expectedTurnId"] = json!("history-45");
    rejected(&mut app, 6, edit, "lost rollback");
    assert_eq!(
        count(
            &profile,
            "SELECT COUNT(*) FROM turn_workspace_contexts WHERE thread_id=?"
        ),
        2
    );
    app.expect_clean_shutdown();

    let mut app = boot(&profile, &source);
    checked(
        &mut app,
        7,
        json!({"type":"threads.recover","threadId":THREAD}),
    );
    let latest = checked(&mut app, 8, request);
    assert_range(&latest, 25, 44);
    assert_eq!(
        latest["turns"][19]["workspaceContext"]["workspaceId"],
        "workspace"
    );
    assert_eq!(
        count(
            &profile,
            "SELECT COUNT(*) FROM turns WHERE thread_id=? AND id='history-45'"
        ),
        0
    );
    assert_eq!(
        count(
            &profile,
            "SELECT COUNT(*) FROM turn_workspace_contexts WHERE thread_id=?"
        ),
        1
    );
    assert_eq!(
        count(
            &profile,
            "SELECT COUNT(*) FROM workspace_execution_reservations WHERE thread_id=?"
        ),
        0
    );
    app.expect_clean_shutdown();
}

#[test]
fn test_file_attachments_should_round_trip_and_keep_an_existing_source_association() {
    let profile = TemporaryProfile::new();
    let (source, path) = prepare_profile(&profile.0);
    git(Path::new(&path), &["init", "-b", "main"]);
    let mut app = boot(&profile, &source);
    checked(
        &mut app,
        3,
        json!({"type":"threads.create","sourceId":source,"projectPath":path,"workspaceId":"workspace"}),
    );
    let mut attachment = json!({"id":"file","kind":"file","source":"dataUrl","name":"../fixture?.bin",
        "value":"data:application/octet-stream;base64,invalid"});
    let mut request = json!({"type":"turn.start","sourceId":source,"threadId":THREAD,"projectPath":path,
        "text":"Fichier de test","attachments":[attachment]});
    rejected(&mut app, 4, request.clone(), "Invalid file attachment");
    attachment["value"] = json!("data:application/octet-stream;base64,AAEAhf8=");
    request["attachments"][0] = attachment;
    let first = send_turn(&mut app, 10, request.clone());
    let opened = checked(
        &mut app,
        11,
        json!({"type":"threads.open","sourceId":source,"threadId":THREAD}),
    );
    let user = &opened["turns"][0]["items"][0];
    assert_eq!(user["content"], "Fichier de test");
    let stored = &user["attachments"][0];
    assert_eq!(stored["name"], "../fixture?.bin");
    assert_eq!(stored["source"], "localPath");
    assert_eq!(stored["sourceId"], source);
    let path_on_source = Path::new(stored["value"].as_str().unwrap());
    assert!(path_on_source.starts_with(profile.0.join("codex-home/opencodex-ui/attachments")));
    assert_eq!(fs::read(path_on_source).unwrap(), [0, 1, 0, 133, 255]);
    assert!(git(Path::new(&path), &["status", "--porcelain"]).is_empty());
    request["attachments"][0] = stored.clone();
    request["attachments"][0]["sourceId"] = json!("other-source");
    rejected(&mut app, 12, request.clone(), "another Codex source");

    send_worktree_turn(&mut app, &source, Path::new(&path), THREAD, 30);
    let before_edit = checked(
        &mut app,
        31,
        json!({"type":"threads.open","threadId":THREAD}),
    );
    let last = before_edit["turns"][1]["id"].clone();
    checked(
        &mut app,
        32,
        json!({"type":"turn.editLast","threadId":THREAD,"sourceId":source,
        "projectPath":path,"expectedTurnId":last,"text":"Correction"}),
    );
    let edited = checked(
        &mut app,
        33,
        json!({"type":"threads.open","threadId":THREAD}),
    );
    assert_eq!(edited["turns"].as_array().unwrap().len(), 1);
    assert_eq!(edited["turns"][0]["id"], first);
    assert_eq!(edited["turns"][0]["items"][0]["attachments"][0], *stored);
    checked(
        &mut app,
        34,
        json!({"type":"threads.delete","threadId":THREAD}),
    );
    assert_eq!(
        count(&profile, "SELECT COUNT(*) FROM threads WHERE id=?"),
        0
    );
    assert_eq!(
        count(
            &profile,
            "SELECT COUNT(*) FROM turn_workspace_contexts WHERE thread_id=?"
        ),
        0
    );
    app.expect_clean_shutdown();
}

/// Prepares a source history larger than two renderer pages without running a model.
fn seed_history(profile: &TemporaryProfile, cwd: &str) {
    let turns: Vec<_> = (1..=45)
        .map(|id| {
            json!({"id":format!("history-{id:02}"),"status":"completed",
        "startedAt":1_700_000_000+id,"fixtureItemPage":id==26,
        "items":[{"id":format!("user-{id}"),"type":"userMessage",
        "content":[{"type":"text","text":format!("Question {id}")}]}]})
        })
        .collect();
    let thread = json!({"id":THREAD,"cwd":cwd,"name":"Conversation existante","status":{"type":"idle"},
        "canAcceptDirectInput":true,"historyMode":"paginated","turns":turns});
    fs::write(
        profile.0.join("transcript.json"),
        json!([[THREAD, thread]]).to_string(),
    )
    .unwrap();
}

/// Opens the native daemon and performs its normal startup handshake.
fn boot(profile: &TemporaryProfile, source: &str) -> Application {
    let mut app = Application::spawn_with_startup(&profile.0, &[], true);
    assert_eq!(app.receive()["result"]["defaultSourceId"], source);
    checked(&mut app, 2, json!({"type":"app.bootstrap"}));
    app
}

/// Reads the same durable cache the Node backend will see on restart.
fn open_cache(profile: &TemporaryProfile) -> Connection {
    Connection::open(profile.0.join("opencodex-cache/opencodex-cache.sqlite")).unwrap()
}

/// Reads a focused state value for the fixture conversation.
fn count(profile: &TemporaryProfile, query: &str) -> i64 {
    open_cache(profile)
        .query_row(query, [THREAD], |row| row.get(0))
        .unwrap()
}

/// Checks and returns an application result from the corresponding desktop request.
fn checked(app: &mut Application, id: u64, request: Value) -> Value {
    app.request(id, request);
    let (reply, _) = until_reply(app, id);
    assert_eq!(reply["ok"], true, "{reply}");
    reply["result"].clone()
}

/// Reads a page through the public request route and checks it is delivered only in the reply.
fn read_page(app: &mut Application, id: u64, source: &str, cursor: &Value) -> Value {
    app.request(
        id,
        json!({"type":"threads.readPage","threadId":THREAD,"sourceId":source,"cursor":cursor}),
    );
    let (reply, events) = until_reply(app, id);
    assert_eq!(reply["ok"], true, "{reply}");
    assert!(
        events.iter().all(|event| !matches!(
            event["type"].as_str(),
            Some("thread.opened" | "thread.turns.prepended")
        )),
        "a history read emitted a desktop navigation or pagination event: {events:?}"
    );
    reply["result"].clone()
}

/// Verifies a reported error without losing later notices from the same application.
fn rejected(app: &mut Application, id: u64, request: Value, expected: &str) {
    app.request(id, request);
    let (reply, _) = until_reply(app, id);
    assert_eq!(reply["ok"], false, "{reply}");
    assert!(reply.to_string().contains(expected), "{reply}");
}

/// Checks both ends and the size of one chronological history page.
fn assert_range(result: &Value, first: usize, last: usize) {
    let turns = result["turns"].as_array().unwrap();
    let ids: Vec<_> = turns
        .iter()
        .map(|turn| turn["id"].as_str().unwrap())
        .collect();
    let expected: Vec<_> = (first..=last)
        .map(|id| format!("history-{id:02}"))
        .collect();
    assert_eq!(ids, expected);
}
