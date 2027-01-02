use std::fs;

use rusqlite::Connection;
use serde_json::{Value, json};

#[path = "support/application.rs"]
mod application;
#[allow(dead_code)]
#[path = "support/native_chat.rs"]
mod native_chat;

use application::{Application, TemporaryProfile};
use native_chat::{prepare_profile, send_turn, until_reply};

const DRAFT: &str = "draft:00000000-0000-4000-8000-000000000001";

#[test]
fn test_discussions_should_browse_files_in_their_own_workspace() {
    let profile = TemporaryProfile::new();
    let (source, _) = prepare_profile(&profile.0);
    let mut app = start(&profile);
    let discussion = success(call(&mut app, 2, creation(&source)));
    let environment = &discussion["environment"];
    let workspaces = success(call(
        &mut app,
        3,
        json!({"type":"projectWorkspaces.list","projectId":environment["id"]}),
    ));
    let directory = environment["path"].as_str().unwrap();
    fs::write(
        std::path::Path::new(directory).join("note.txt"),
        "Fichier de discussion",
    )
    .unwrap();
    let mut target = json!({"projectId":environment["id"],"workspaceId":workspaces[0]["id"],
        "sourceId":source,"workspacePath":directory,"path":""});

    let listing = success(call(
        &mut app,
        4,
        json!({"type":"workspaceFiles.list","target":target}),
    ));
    assert_eq!(listing["ok"], true, "{listing}");
    assert_eq!(listing["value"][0]["name"], "note.txt");
    target["path"] = json!("note.txt");
    let file = success(call(
        &mut app,
        5,
        json!({"type":"workspaceFiles.read","target":target}),
    ));
    assert_eq!(file["value"]["content"], "Fichier de discussion");

    target["sourceId"] = json!("different-source");
    let rejected = success(call(
        &mut app,
        6,
        json!({"type":"workspaceFiles.read","target":target}),
    ));
    assert_eq!(rejected["code"], "unavailable");
    assert_eq!(
        rejected["details"],
        "Requested source does not own this checkout."
    );
    assert_refused(
        call(
            &mut app,
            7,
            json!({"type":"git.status","sourceId":source,"projectPath":directory}),
        ),
        "The checkout does not belong to this source",
    );
    app.expect_clean_shutdown();
}

#[test]
fn test_discussions_should_stop_an_application_waiting_for_another_discussion_owner() {
    let profile = TemporaryProfile::new();
    let (source, _) = prepare_profile(&profile.0);
    let config = profile.0.join("docker-containers.json");
    fs::write(&config, json!({"holdDiscussionSetup":true}).to_string()).unwrap();
    let mut creator = start(&profile);
    creator.request(2, creation(&source));
    let indicator = profile.0.join("discussion-waiting.txt");
    let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !indicator.is_file() {
        assert!(
            std::time::Instant::now() < until,
            "Codex should be waiting to finish setup"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let mut observer = start(&profile);
    observer.request(2, creation(&source));
    let pending = success(call(&mut observer, 3, json!({"type":"discussions.list"})));
    observer.expect_clean_shutdown();
    creator.expect_clean_shutdown();

    fs::write(&config, "{}").unwrap();
    let mut reopened = start(&profile);
    let created = success(call(&mut reopened, 2, creation(&source)));
    assert_eq!(
        created["environment"]["id"],
        pending[0]["environment"]["id"]
    );
    assert_eq!(
        fs::read_to_string(profile.0.join("discussion-starts.txt"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    reopened.expect_clean_shutdown();
}

#[test]
fn test_discussions_should_keep_one_native_identity_when_two_applications_send_the_same_draft() {
    let profile = TemporaryProfile::new();
    let (source, _) = prepare_profile(&profile.0);
    let mut first = start(&profile);
    let mut second = start(&profile);
    let create = creation(&source);
    first.request(2, create.clone());
    second.request(2, create.clone());
    let (first_created, first_notices) = until_reply(&first, 2);
    let (second_created, second_notices) = until_reply(&second, 2);
    let first_created = success(first_created);
    let second_created = success(second_created);
    let environment = &first_created["environment"];
    let thread = &first_created["threads"][0];
    let id = thread["id"].as_str().unwrap();
    assert_eq!(thread["sourceId"], source);
    assert_eq!(thread["discussionEnvironmentId"], environment["id"]);
    assert_eq!(second_created["environment"]["id"], environment["id"]);
    assert_eq!(second_created["threads"][0]["id"], id);
    let starts = fs::read_to_string(profile.0.join("discussion-starts.txt")).unwrap();
    assert_eq!(
        starts.lines().count(),
        1,
        "only one thread/start may reach Codex"
    );
    let first_created_thread = first_notices
        .iter()
        .any(|event| event["type"] == "thread.created");
    let events = first_notices
        .into_iter()
        .chain(second_notices)
        .filter(|event| event["type"] == "thread.created")
        .collect::<Vec<_>>();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["clientDraftId"], DRAFT);
    assert_eq!(
        events[0]["thread"]["discussionEnvironmentId"],
        environment["id"]
    );

    let project_catalogue = success(call(&mut first, 3, json!({"type":"projects.list"})));
    assert_eq!(project_catalogue.as_array().unwrap().len(), 1);
    assert_eq!(project_catalogue[0]["id"], "project");
    let directory = environment["path"].as_str().unwrap();
    assert!(std::path::Path::new(directory).is_dir());
    let (mut owner, mut observer) = if first_created_thread {
        (first, second)
    } else {
        (second, first)
    };
    observer.expect_clean_shutdown();
    let turn = send_turn(
        &mut owner,
        4,
        json!({"type":"turn.start","threadId":id,"sourceId":source,
        "projectPath":directory,"text":"Continue the personal discussion."}),
    );
    let history = success(call(
        &mut owner,
        5,
        json!({"type":"threads.open","threadId":id,"sourceId":source}),
    ));
    assert_eq!(
        history["thread"]["discussionEnvironmentId"],
        environment["id"]
    );
    assert_eq!(history["turns"][0]["id"], turn);
    fs::write(
        profile.0.join("docker-containers.json"),
        json!({"threadReadCwd":"/stale-catalogue-path"}).to_string(),
    )
    .unwrap();
    success(call(
        &mut owner,
        6,
        json!({"type":"threads.archive","threadId":id}),
    ));
    assert_eq!(
        success(call(&mut owner, 7, json!({"type":"discussions.list"}))),
        json!([])
    );
    let archived = success(call(
        &mut owner,
        8,
        json!({"type":"discussions.list","archived":true}),
    ));
    assert_eq!(archived[0]["threads"][0]["id"], id);
    success(call(
        &mut owner,
        9,
        json!({"type":"threads.unarchive","threadId":id}),
    ));
    let restored = success(call(&mut owner, 10, json!({"type":"discussions.list"})));
    assert_eq!(restored[0]["threads"][0]["id"], id);
    success(call(
        &mut owner,
        11,
        json!({"type":"threads.archive","threadId":id}),
    ));
    success(call(
        &mut owner,
        12,
        json!({"type":"threads.delete","threadId":id}),
    ));
    let stale = call(&mut owner, 13, create);
    assert_refused(stale, "removed or archived");
    owner.expect_clean_shutdown();
}

#[test]
fn test_discussions_should_recover_a_disconnected_creation_by_its_original_engine_identity() {
    let profile = TemporaryProfile::new();
    let (source, _) = prepare_profile(&profile.0);
    let mut app = start(&profile);
    let config = profile.0.join("docker-containers.json");
    fs::write(
        &config,
        json!({"discussionStart":"disconnectAfter"}).to_string(),
    )
    .unwrap();
    let reply = call(&mut app, 2, creation(&source));
    assert_eq!(reply["ok"], false, "{reply}");
    let transcript: Value =
        serde_json::from_slice(&fs::read(profile.0.join("transcript.json")).unwrap()).unwrap();
    let actual_id = transcript[0][0].as_str().unwrap();
    let pending = success(call(&mut app, 3, json!({"type":"discussions.list"})));
    assert_eq!(pending[0]["pendingCreation"]["clientDraftId"], DRAFT);
    let primary = success(call(
        &mut app,
        4,
        json!({"type":"projectWorkspaces.list","projectId":pending[0]["environment"]["id"]}),
    ));
    app.expect_clean_shutdown();

    fs::write(&config, "{}").unwrap();
    let mut app = start(&profile);
    success(call(
        &mut app,
        2,
        json!({"type":"projectWorkspaces.execution.reconcile","workspaceId":primary[0]["id"]}),
    ));
    let resumed = success(call(&mut app, 3, creation(&source)));
    assert_eq!(
        resumed["environment"]["id"],
        pending[0]["environment"]["id"]
    );
    assert_eq!(resumed["threads"][0]["id"], actual_id);
    assert_eq!(
        fs::read_to_string(profile.0.join("discussion-starts.txt"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    app.expect_clean_shutdown();
}

#[test]
fn test_discussions_should_retain_an_unconfirmed_draft_until_its_owner_cancels() {
    let profile = TemporaryProfile::new();
    let (source, _) = prepare_profile(&profile.0);
    let mut app = start(&profile);
    fs::write(
        profile.0.join("docker-containers.json"),
        json!({"discussionStart":"errorBefore"}).to_string(),
    )
    .unwrap();
    assert_refused(
        call(&mut app, 2, creation(&source)),
        "lost discussion creation",
    );
    assert_refused(
        call(&mut app, 3, creation(&source)),
        "creation is unresolved",
    );
    let pending = success(call(&mut app, 4, json!({"type":"discussions.list"})));
    let environment = &pending[0]["environment"];
    let cancel = json!({"type":"discussions.cancelCreation","environmentId":environment["id"],"sourceId":source});
    let mut foreign = cancel.clone();
    foreign["sourceId"] = json!("different-source");
    assert_refused(call(&mut app, 5, foreign), "requested source");
    success(call(&mut app, 6, cancel));
    assert_eq!(
        success(call(&mut app, 7, json!({"type":"discussions.list"}))),
        json!([])
    );
    assert_refused(call(&mut app, 8, creation(&source)), "cancelled");
    assert!(std::path::Path::new(environment["path"].as_str().unwrap()).is_dir());
    let database =
        Connection::open(profile.0.join("opencodex-cache/opencodex-cache.sqlite")).unwrap();
    let count: u32 = database
        .query_row(
            "SELECT COUNT(*) FROM workspace_execution_reservations",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, 0);
    assert_eq!(
        fs::read_to_string(profile.0.join("discussion-starts.txt"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    app.expect_clean_shutdown();
}

/// Opens a daemon against the test profile without a compatibility worker.
fn start(profile: &TemporaryProfile) -> Application {
    let app = Application::spawn(&profile.0, &[]);
    let opened = app.receive();
    assert_eq!(opened["ok"], true, "{opened}");
    app
}

/// Builds the request sent by a personal conversation draft on its first submission.
fn creation(source: &str) -> Value {
    json!({"type":"discussions.create","sourceId":source,"clientDraftId":DRAFT})
}

/// Sends an application request and consumes its correlated response.
fn call(app: &mut Application, id: u64, request: Value) -> Value {
    app.request(id, request);
    until_reply(app, id).0
}

/// Extracts a result only when the application acknowledged the request.
fn success(frame: Value) -> Value {
    assert_eq!(frame["ok"], true, "{frame}");
    frame["result"].clone()
}

/// Checks rejection without depending on the exact text of an RPC transport error.
fn assert_refused(frame: Value, fragment: &str) {
    assert_eq!(frame["ok"], false, "{frame}");
    assert!(
        frame["message"]
            .as_str()
            .is_some_and(|message| message.contains(fragment)),
        "{frame}"
    );
}
