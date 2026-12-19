use rusqlite::Connection;
use serde_json::{Value, json};

#[path = "support/application.rs"]
mod application;
use application::{Application, TemporaryProfile};

#[test]
fn test_project_goal_drafts_should_merge_concurrent_edits_and_keep_archive_state() {
    let profile = TemporaryProfile::new();
    let mut first = start(&profile);
    let mut second = start(&profile);
    install_project(&profile);
    let create = json!({"type":"projectGoals.create","projectId":"project","name":"",
        "objective":"  Check the fixture.  ","tokenBudget":null});
    first.request(2, create.clone());
    second.request(2, create);
    let goal = result(reply(&first, 2));
    let other = result(reply(&second, 2));
    let mut names = [
        goal["name"].as_str().unwrap(),
        other["name"].as_str().unwrap(),
    ];
    names.sort();
    assert_eq!(
        names,
        ["Goal 1", "Goal 2"],
        "concurrent drafts should allocate distinct names"
    );
    assert_eq!(goal["objective"], "Check the fixture.");
    assert_eq!(goal["status"], "draft");

    let id = &goal["id"];
    first.request(
        3,
        json!({"type":"projectGoals.update","goalId":id,"patch":{"name":"Review"}}),
    );
    second.request(3, json!({"type":"projectGoals.update","goalId":id,"patch":{"objective":"Second edit.","tokenBudget":400}}));
    result(reply(&first, 3));
    result(reply(&second, 3));
    let archived = result(ask(
        &mut first,
        4,
        json!({"type":"projectGoals.archive","goalId":id}),
    ));
    assert_eq!(archived["name"], "Review");
    assert_eq!(archived["objective"], "Second edit.");
    assert_eq!(archived["tokenBudget"], 400);
    assert_eq!(archived["isArchived"], true);
    let visible = result(ask(
        &mut first,
        5,
        json!({"type":"projectGoals.list","projectId":"project"}),
    ));
    assert_eq!(visible.as_array().unwrap().len(), 1);
    first.expect_clean_shutdown();

    let restored = result(ask(
        &mut second,
        4,
        json!({"type":"projectGoals.unarchive","goalId":id}),
    ));
    assert_eq!(restored["isArchived"], false);
    assert_eq!(restored["archivedAt"], Value::Null);
    result(ask(
        &mut second,
        5,
        json!({"type":"projectGoals.delete","goalId":other["id"]}),
    ));
    let persisted = result(ask(
        &mut second,
        6,
        json!({"type":"projectGoals.list","projectId":"project","includeArchived":true}),
    ));
    assert_eq!(persisted, json!([restored]));
    second.expect_clean_shutdown();
}

#[test]
fn test_project_goal_execution_should_keep_source_chat_and_counters_when_syncing() {
    let profile = TemporaryProfile::new();
    let mut app = start(&profile);
    install_project(&profile);
    let goal = result(ask(
        &mut app,
        2,
        json!({"type":"projectGoals.create","projectId":"project","name":"Verification",
        "objective":"Check the fixture.","tokenBudget":1000}),
    ));
    let id = goal["id"].as_str().unwrap();
    let active = result(execution(
        &mut app,
        3,
        id,
        json!({"status":"active","sourceId":"source",
        "threadId":"conversation","workspaceId":"workspace","cwd":"/fixture","tokensUsed":120,"timeUsedSeconds":4,
        "launchedAt":"2026-01-01T10:00:00.000Z"}),
    ));
    assert_eq!(active["launchedAt"], "2026-01-01T10:00:00.000Z");
    refuse(
        execution(
            &mut app,
            4,
            id,
            json!({"status":"paused","threadId":"different-conversation"}),
        ),
        "another chat",
    );
    refuse(
        execution(&mut app, 5, id, json!({"status":"paused","sourceId":null})),
        "another Codex source",
    );
    refuse(
        ask(
            &mut app,
            6,
            json!({"type":"projectGoals.update","goalId":id,"patch":{"tokenBudget":null}}),
        ),
        "cannot be changed",
    );
    refuse(
        ask(
            &mut app,
            7,
            json!({"type":"projectGoals.archive","goalId":id}),
        ),
        "must be stopped",
    );
    let paused = result(execution(
        &mut app,
        8,
        id,
        json!({"status":"paused","tokensUsed":90,"timeUsedSeconds":8}),
    ));
    assert_eq!(paused["sourceId"], "source");
    assert_eq!(paused["threadId"], "conversation");
    assert_eq!(paused["tokensUsed"], 120);
    assert_eq!(paused["timeUsedSeconds"], 8);
    assert!(paused["pausedAt"].is_string());

    let completed = result(execution(
        &mut app,
        9,
        id,
        json!({"status":"complete","tokensUsed":240}),
    ));
    assert_eq!(completed["status"], "complete");
    assert_eq!(completed["tokensUsed"], 240);
    assert!(completed["completedAt"].is_string());
    refuse(
        execution(&mut app, 10, id, json!({"status":"active"})),
        "finished goal",
    );
    refuse(
        ask(
            &mut app,
            11,
            json!({"type":"projectGoals.delete","goalId":id}),
        ),
        "cannot be deleted",
    );
    assert_eq!(
        result(ask(
            &mut app,
            12,
            json!({"type":"projectGoals.archive","goalId":id})
        ))["isArchived"],
        true
    );
    refuse(
        execution(&mut app, 13, id, json!({"status":"complete"})),
        "archived goal",
    );
    app.expect_clean_shutdown();
}

/// Opens the daemon in its standalone mode for the isolated profile.
fn start(profile: &TemporaryProfile) -> Application {
    let app = Application::spawn(&profile.0, &[]);
    let opened = app.receive();
    assert_eq!(opened["ok"], true, "{opened}");
    app
}

/// Seeds a project in the historical cache schema without requiring a Codex process.
fn install_project(profile: &TemporaryProfile) {
    let db = Connection::open(profile.0.join("opencodex-cache/opencodex-cache.sqlite")).unwrap();
    db.execute("INSERT INTO projects(id,source_key,path,kind,default_name,created_at,updated_at,last_seen_at)
        VALUES('project','orphan','/fixture','project','Fixture','2026-01-01','2026-01-01','2026-01-01')", []).unwrap();
}

/// Sends a native snapshot update through the same route as the project's goal panel.
fn execution(app: &mut Application, request_id: u64, goal: &str, patch: Value) -> Value {
    ask(
        app,
        request_id,
        json!({"type":"projectGoals.execution.update","goalId":goal,"patch":patch}),
    )
}

/// Sends an application request then waits for its reply.
fn ask(app: &mut Application, id: u64, request: Value) -> Value {
    app.request(id, request);
    reply(app, id)
}

/// Matches the request ID while ignoring the daemon's other notices.
fn reply(app: &Application, id: u64) -> Value {
    loop {
        let frame = app.receive();
        if frame["id"] == id {
            return frame;
        }
    }
}

/// Returns the result of a successful catalogue request.
fn result(frame: Value) -> Value {
    assert_eq!(frame["ok"], true, "{frame}");
    frame["result"].clone()
}

/// Checks that a durable guard rejects the edit for the expected reason.
fn refuse(frame: Value, message: &str) {
    assert_eq!(frame["ok"], false, "{frame}");
    assert!(
        frame["message"]
            .as_str()
            .is_some_and(|value| value.contains(message)),
        "{frame}"
    );
}
