use std::fs;
use std::path::Path;

use rusqlite::{Connection, params};
use serde_json::{Value, json};

#[path = "support/application.rs"]
mod application;
#[allow(dead_code)]
#[path = "support/native_chat.rs"]
mod native_chat;
use application::{Application, TemporaryProfile};
use native_chat::{git, prepare_profile, until_reply};

#[test]
fn test_project_catalogue_should_preserve_concurrent_patches_and_detach_deleted_project_chats() {
    let profile = TemporaryProfile::new();
    let (source, path) = prepare_profile(&profile.0);
    let database = open_database(&profile);
    database.execute(
        "INSERT INTO threads(id,source_id,project_id,cwd,title) VALUES('chat',?1,'project',?2,'Keep me')",
        params![source, path],
    ).unwrap();
    let mut app = boot(&profile, &source);
    let mut other = boot(&profile, &source);
    app.request(
        2,
        json!({"type":"projects.preferences.update","projectId":"project",
        "patch":{"git":{"syncStrategy":"rebase"},"workspaceRetention":{"days":30}}}),
    );
    other.request(
        2,
        json!({"type":"projects.preferences.update","projectId":"project",
        "patch":{"git":{"referenceTagName":"base"}}}),
    );
    for client in [&mut app, &mut other] {
        let (reply, events) = until_reply(client, 2);
        assert_eq!(reply["ok"], true, "{reply}");
        assert!(
            events
                .iter()
                .any(|event| event["type"] == "projects.updated"
                    && event["projects"][0] == reply["result"]),
            "{reply} {events:?}"
        );
    }

    let renamed = checked(
        &mut app,
        3,
        json!({"type":"projects.displayName.update","projectId":"project","displayName":"  Renamed  "}),
    );
    assert_eq!(renamed["displayName"], "Renamed");
    assert_eq!(
        renamed["preferences"]["git"],
        json!({"referenceTagName":"base","syncStrategy":"rebase"})
    );
    assert_eq!(renamed["preferences"]["workspaceRetention"]["days"], 30);
    assert_eq!(renamed["sourceId"], source);
    checked(
        &mut app,
        4,
        json!({"type":"projects.setHidden","projectId":"project","isHidden":true}),
    );
    let stored = checked(&mut other, 3, json!({"type":"projects.list"}));
    assert_eq!(stored[0]["isHidden"], true);
    checked(
        &mut app,
        5,
        json!({"type":"projects.delete","projectId":"project"}),
    );
    let chat = database
        .query_row(
            "SELECT source_id,project_id,title FROM threads WHERE id='chat'",
            [],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(chat, (source, None, "Keep me".into()));
    assert!(Path::new(&path).is_dir());
    app.expect_clean_shutdown();
    other.expect_clean_shutdown();
}

#[test]
fn test_project_statistics_should_exclude_child_chats_and_match_the_exact_source() {
    let profile = TemporaryProfile::new();
    let (source, path) = prepare_profile(&profile.0);
    let database = open_database(&profile);
    let usage = json!({"total":{"totalTokens":15,"inputTokens":10,"cachedInputTokens":1,
        "outputTokens":5,"reasoningOutputTokens":2}})
    .to_string();
    for (id, owner, parent, kind, usage) in [
        ("chat", Some(source.as_str()), None, "cli", usage.as_str()),
        ("corrupt", Some(source.as_str()), None, "cli", "{malformed"),
        (
            "child",
            Some(source.as_str()),
            Some("chat"),
            "cli",
            usage.as_str(),
        ),
        (
            "agent",
            Some(source.as_str()),
            None,
            "subAgentReview",
            usage.as_str(),
        ),
        ("orphan", None, None, "cli", usage.as_str()),
    ] {
        database.execute(
            "INSERT INTO threads(id,source_id,cwd,title,parent_thread_id,thread_source,token_usage_json)
             VALUES(?1,?2,?3,'Fixture',?4,?5,?6)",
            params![id, owner, path, parent, kind, usage],
        ).unwrap();
    }
    let mut app = boot(&profile, &source);
    let stats = checked(
        &mut app,
        2,
        json!({"type":"projects.statistics.read","sourceId":source,"projectPath":path}),
    );
    assert_eq!(
        stats,
        json!({"chatCount":2,"chatsWithTokenUsage":1,"chatsWithoutTokenUsage":1,
        "tokenUsage":{"totalTokens":15,"inputTokens":10,"cachedInputTokens":1,"outputTokens":5,"reasoningOutputTokens":2}})
    );
    let orphan = checked(
        &mut app,
        3,
        json!({"type":"projects.statistics.read","sourceId":null,"projectPath":path}),
    );
    assert_eq!(orphan["chatCount"], 1);
    assert_eq!(orphan["tokenUsage"], stats["tokenUsage"]);
    app.expect_clean_shutdown();
}

#[test]
fn test_project_clone_should_publish_the_new_project_and_leave_an_occupied_directory_intact() {
    let profile = TemporaryProfile::new();
    let (source, repository) = prepare_profile(&profile.0);
    let repo = Path::new(&repository);
    git(repo, &["init", "-b", "main"]);
    let tree = git(repo, &["write-tree"]);
    let commit = git(
        repo,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit-tree",
            &tree,
            "-m",
            "fixture",
        ],
    );
    git(repo, &["update-ref", "refs/heads/main", &commit]);
    let destination = profile.0.join("cloned project");
    fs::create_dir(&destination).unwrap();
    let mut app = Application::spawn_with_env(
        &profile.0,
        &[],
        false,
        &[(
            "OPENCODEX_TEST_GIT_ROOT".into(),
            profile.0.clone().into_os_string(),
        )],
    );
    assert_eq!(app.receive()["result"]["defaultSourceId"], source);
    let clone = json!({"type":"projects.clone","sourceId":source,"repositoryUrl":repository,"destinationPath":destination});
    app.request(2, clone.clone());
    let (reply, events) = until_reply(&mut app, 2);
    assert_eq!(reply["ok"], true, "{reply}");
    let project = &reply["result"];
    assert_eq!(project["sourceId"], source);
    assert_eq!(project["path"], json!(destination));
    assert_eq!(git(&destination, &["rev-parse", "HEAD"]), commit);
    assert!(
        events
            .iter()
            .any(|event| event["type"] == "project.opened" && event["project"] == *project)
    );
    let owner = open_database(&profile).query_row(
        "SELECT path FROM project_workspaces WHERE project_id=?1 AND source_id=?2 AND is_primary=1",
        params![project["id"].as_str(), source], |row| row.get::<_, String>(0),
    ).unwrap();
    assert_eq!(Path::new(&owner), destination);

    let occupied = profile.0.join("occupied");
    fs::create_dir(&occupied).unwrap();
    fs::write(occupied.join("keep.txt"), "keep").unwrap();
    let mut failure = clone;
    failure["destinationPath"] = json!(occupied);
    app.request(3, failure);
    let (reply, events) = until_reply(&mut app, 3);
    assert_eq!(reply["ok"], false, "{reply}");
    assert!(
        reply["message"]
            .as_str()
            .unwrap()
            .contains("already exists"),
        "{reply}"
    );
    assert!(events.iter().all(|event| event["type"] != "project.opened"));
    assert_eq!(
        fs::read_to_string(occupied.join("keep.txt")).unwrap(),
        "keep"
    );
    assert!(!occupied.join(".git").exists());
    app.expect_clean_shutdown();
}

#[test]
fn test_project_trust_should_publish_source_scoped_stderr_and_write_only_the_reviewed_path() {
    let profile = TemporaryProfile::new();
    let (source, original) = prepare_profile(&profile.0);
    let path = profile.0.join("project.with.dots");
    fs::rename(original, &path).unwrap();
    let database = open_database(&profile);
    database
        .execute(
            "UPDATE projects SET path=?1 WHERE id='project'",
            [path.to_str()],
        )
        .unwrap();
    database
        .execute(
            "UPDATE project_workspaces SET path=?1 WHERE id='workspace'",
            [path.to_str()],
        )
        .unwrap();
    let fixture = profile.0.join("trust-fixture.json");
    fs::write(&fixture, json!({"path":path,"trusted":false}).to_string()).unwrap();

    let mut app = boot(&profile, &source);
    app.request(2, json!({"type":"sourceInstances.start","sourceId":source}));
    let (reply, events) = until_reply(&mut app, 2);
    assert_eq!(reply["ok"], true, "{reply}");
    let warning = if let Some(event) = events
        .into_iter()
        .find(|event| event["type"] == "project.trust.required")
    {
        event
    } else {
        loop {
            let frame = app.receive();
            if frame["notice"]["event"]["type"] == "project.trust.required" {
                break frame["notice"]["event"].clone();
            }
        }
    };
    assert_eq!(warning["sourceId"], source);
    assert_eq!(warning["projectPath"], json!(path));
    assert_eq!(warning["disabledFolders"], json!([path.join(".codex")]));
    app.request(
        3,
        json!({"type":"project.trust","sourceId":"another-source","projectPath":path}),
    );
    assert_eq!(until_reply(&mut app, 3).0["ok"], false);
    app.request(
        4,
        json!({"type":"project.trust","sourceId":source,"projectPath":path}),
    );
    let (reply, events) = until_reply(&mut app, 4);
    assert_eq!(reply["ok"], true, "{reply}");
    assert!(
        events
            .iter()
            .any(|event| event["type"] == "project.trust.completed"
                && event["sourceId"] == source
                && event["projectPath"] == json!(path))
    );
    let confirmed: Value = serde_json::from_slice(&fs::read(fixture).unwrap()).unwrap();
    assert_eq!(confirmed["trusted"], true);
    app.expect_clean_shutdown();
}

/// Opens the profile's SQLite file for data assertions independent of the desktop DTOs.
fn open_database(profile: &TemporaryProfile) -> Connection {
    Connection::open(profile.0.join("opencodex-cache/opencodex-cache.sqlite")).unwrap()
}

/// Starts a worker-free application with an already initialized test profile.
fn boot(profile: &TemporaryProfile, source: &str) -> Application {
    let app = Application::spawn(&profile.0, &[]);
    let opened = app.receive();
    assert_eq!(opened["result"]["defaultSourceId"], source, "{opened}");
    app
}

/// Returns one confirmed protocol result.
fn checked(app: &mut Application, id: u64, request: Value) -> Value {
    app.request(id, request);
    let (reply, _) = until_reply(app, id);
    assert_eq!(reply["ok"], true, "{reply}");
    reply["result"].clone()
}
