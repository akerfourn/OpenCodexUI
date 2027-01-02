use std::fs;
use std::path::Path;

use rusqlite::{Connection, params};
use serde_json::{Value, json};

use super::{Application, Browser, Relay, TemporaryProfile, boot, native_chat, request, wait_for};

#[test]
fn test_remote_sharing_should_keep_each_modes_choices_and_validate_project_access() {
    let profile = TemporaryProfile::new();
    let (source, _) = native_chat::prepare_profile(&profile.0);
    add_project(&profile.0, "second", "Second", "project", Some(&source));
    add_project(
        &profile.0,
        "private",
        "Private",
        "discussion",
        Some(&source),
    );
    add_project(&profile.0, "orphan", "Orphan", "project", None);
    let database = profile.0.join("relay.sqlite");
    let relay = Relay::start(&database, None);
    let owner = Browser::new(&relay.origin, &database, "owner");
    let mut daemon = boot(&profile);
    let active = pair(&mut daemon, &owner, &relay);
    let id = wait_for(|| {
        owner
            .online()
            .then(|| owner.instances()[0]["id"].as_str().unwrap().to_owned())
    });
    assert_eq!(active["sharingMode"], "selected");
    assert_eq!(active["sharedProjectIds"], json!([]));
    expect_catalogue(&owner, &id, &[]);

    assert_eq!(
        share(&mut daemon, 5, &source, true)["sharedProjectIds"],
        json!(["project"])
    );
    expect_catalogue(&owner, &id, &["project"]);
    daemon.expect_clean_shutdown();
    wait_for(|| (!owner.online()).then_some(()));

    discard_new_profile_fields(&profile.0);
    let mut daemon = boot(&profile);
    let restored = request(&mut daemon, 2, json!({"type":"remoteAccess.read"}));
    assert_eq!(restored["sharingMode"], "selected");
    assert_eq!(restored["sharedProjectIds"], json!(["project"]));
    assert_eq!(restored["shareCommandDetails"], false);
    expect_catalogue(&owner, &id, &["project"]);

    let all = mode(&mut daemon, 3, "allExceptExcluded");
    assert_eq!(all["sharedProjectIds"], json!(["project", "second"]));
    expect_catalogue(&owner, &id, &["project", "second"]);
    assert_eq!(
        owner
            .chat(&id, json!({"op":"threads","projectId":"project"}))
            .0,
        200
    );
    for ineligible in ["private", "orphan"] {
        assert_eq!(
            owner
                .chat(&id, json!({"op":"threads","projectId":ineligible}))
                .0,
            404
        );
    }

    assert_eq!(
        share(&mut daemon, 4, &source, false)["sharedProjectIds"],
        json!(["second"])
    );
    expect_catalogue(&owner, &id, &["second"]);
    assert_eq!(
        owner
            .chat(&id, json!({"op":"threads","projectId":"project"}))
            .0,
        404
    );
    add_project(&profile.0, "future", "Future", "project", Some(&source));
    expect_catalogue(&owner, &id, &["future", "second"]);

    assert_eq!(
        mode(&mut daemon, 5, "selected")["sharedProjectIds"],
        json!(["project"])
    );
    expect_catalogue(&owner, &id, &["project"]);
    assert_eq!(
        mode(&mut daemon, 6, "allExceptExcluded")["sharedProjectIds"],
        json!(["future", "second"])
    );
    daemon.expect_clean_shutdown();
    wait_for(|| (!owner.online()).then_some(()));

    let mut reopened = boot(&profile);
    let state = request(&mut reopened, 2, json!({"type":"remoteAccess.read"}));
    assert_eq!(state["sharingMode"], "allExceptExcluded");
    assert_eq!(state["sharedProjectIds"], json!(["future", "second"]));
    expect_catalogue(&owner, &id, &["future", "second"]);
    reopened.expect_clean_shutdown();
}

#[test]
fn test_command_details_should_require_local_consent_and_the_shared_conversation() {
    let profile = TemporaryProfile::new();
    let (source, _) = native_chat::prepare_profile(&profile.0);
    add_project(&profile.0, "private", "Private", "project", Some(&source));
    add_cached_command(&profile.0, &source, "project", "public-thread");
    add_cached_command(&profile.0, &source, "private", "private-thread");
    let database = profile.0.join("relay.sqlite");
    let relay = Relay::start(&database, None);
    let owner = Browser::new(&relay.origin, &database, "owner");
    let mut daemon = boot(&profile);
    assert_eq!(
        pair(&mut daemon, &owner, &relay)["shareCommandDetails"],
        false
    );
    let instance = wait_for(|| {
        owner
            .online()
            .then(|| owner.instances()[0]["id"].as_str().unwrap().to_owned())
    });
    share(&mut daemon, 5, &source, true);
    expect_catalogue(&owner, &instance, &["project"]);
    let command = json!({"op":"commandDetails","projectId":"project","threadId":"public-thread",
        "turnId":"turn","itemId":"command"});
    let follow = json!({"op":"follow","projectId":"project","threadId":"public-thread",
        "after":{"streamId":"fixture","revision":0}});
    assert_eq!(owner.chat(&instance, command.clone()).0, 404);
    assert_eq!(
        owner.chat(&instance, follow.clone()).1["commandDetailsShared"],
        false
    );

    let enabled = request(
        &mut daemon,
        6,
        json!({"type":"remoteAccess.setCommandDetailsSharing","enabled":true}),
    );
    assert_eq!(enabled["shareCommandDetails"], true);
    let data = wait_for(|| {
        let (status, data) = owner.chat(&instance, command.clone());
        (status == 200).then_some(data)
    });
    assert_eq!(data["command"], "fixture-command");
    assert_eq!(data["cwd"], "/fixture");
    assert_eq!(data["output"], "fixture-output\n");
    assert_eq!(data["exitCode"], 0);
    assert_eq!(data["durationMs"], 30);
    assert_eq!(data["running"], false);
    assert_eq!(data["outputTruncated"], false);
    let (status, chat) = owner.chat(&instance, follow.clone());
    assert_eq!(status, 200);
    assert_eq!(chat["commandDetailsShared"], true);
    assert!(!chat.to_string().contains("fixture-output"));
    let mut unrelated = command.clone();
    unrelated["threadId"] = json!("private-thread");
    assert_eq!(owner.chat(&instance, unrelated.clone()).0, 404);
    unrelated["projectId"] = json!("private");
    assert_eq!(owner.chat(&instance, unrelated).0, 404);

    daemon.expect_clean_shutdown();
    wait_for(|| (!owner.online()).then_some(()));
    let mut reopened = boot(&profile);
    let restored = request(&mut reopened, 2, json!({"type":"remoteAccess.read"}));
    assert_eq!(restored["shareCommandDetails"], true);
    wait_for(|| owner.online().then_some(()));
    assert_eq!(owner.chat(&instance, command.clone()).0, 200);
    request(
        &mut reopened,
        3,
        json!({"type":"remoteAccess.setCommandDetailsSharing","enabled":false}),
    );
    wait_for(|| {
        let (status, chat) = owner.chat(&instance, follow.clone());
        (status == 200 && chat["commandDetailsShared"] == false).then_some(())
    });
    assert_eq!(owner.chat(&instance, command).0, 404);
    reopened.expect_clean_shutdown();
}

/// Adds a completed command to a deterministic local history entry.
fn add_cached_command(profile: &Path, source: &str, project: &str, thread: &str) {
    let database =
        Connection::open(profile.join("opencodex-cache/opencodex-cache.sqlite")).unwrap();
    database.execute(
        "INSERT INTO threads (id,source_id,project_id,cwd,title) VALUES (?1,?2,?3,'/fixture','Fixture')",
        params![thread, source, project],
    ).unwrap();
    let turn = json!({"id":"turn","status":"completed","items":[{
        "id":"command","type":"commandExecution","command":"fixture-command","cwd":"/fixture",
        "status":"completed","aggregatedOutput":"\u{1b}[32mfixture-output\u{1b}[0m\n","exitCode":0,"durationMs":30
    }]});
    database
        .execute(
            "INSERT INTO turns (id,thread_id,status,raw_json,updated_at)
         VALUES ('turn',?1,'completed',?2,'2025-01-01')",
            params![thread, turn.to_string()],
        )
        .unwrap();
}

/// Activates a fixture binding and restores it automatically after a daemon restart.
fn pair(daemon: &mut Application, owner: &Browser, relay: &Relay) -> Value {
    let pending = request(
        daemon,
        2,
        json!({"type":"remoteAccess.begin","relayUrl":relay.origin,"label":"Studio"}),
    );
    let code = pending["pending"]["userCode"].as_str().unwrap();
    assert_eq!(owner.approve(code, &relay.origin), 204);
    request(daemon, 3, json!({"type":"remoteAccess.read"}));
    request(
        daemon,
        4,
        json!({"type":"remoteAccess.activate","enabled":true}),
    )
}

/// Applies the explicit source-scoped decision used by both project menus.
fn share(daemon: &mut Application, id: u64, source: &str, enabled: bool) -> Value {
    request(
        daemon,
        id,
        json!({"type":"remoteAccess.shareProject","projectId":"project","sourceId":source,"enabled":enabled}),
    )
}

/// Applies the sharing policy selected on the desktop.
fn mode(daemon: &mut Application, id: u64, mode: &str) -> Value {
    request(
        daemon,
        id,
        json!({"type":"remoteAccess.setSharingMode","mode":mode}),
    )
}

/// Waits for the socket generation to serve the expected catalogue.
fn expect_catalogue(owner: &Browser, instance_id: &str, expected: &[&str]) {
    wait_for(|| {
        let (status, data) = owner.chat(instance_id, json!({"op":"projects"}));
        let ids: Vec<_> = data
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|project| project["id"].as_str())
            .collect();
        (status == 200 && ids == expected).then_some(())
    });
}

/// Recreates the previous release's format in the fixture, preserving the existing grant.
fn discard_new_profile_fields(profile: &Path) {
    let path = profile.join("remote-access.json");
    let mut previous: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let fields = previous.as_object_mut().unwrap();
    assert_eq!(fields.remove("sharingMode"), Some(json!("selected")));
    assert_eq!(fields.remove("excludedProjectIds"), Some(json!([])));
    assert_eq!(fields.remove("shareCommandDetails"), Some(json!(false)));
    fs::write(path, serde_json::to_vec(&previous).unwrap()).unwrap();
}

/// Adds a deterministic catalogue entry without relying on a running Codex process.
fn add_project(profile: &Path, id: &str, name: &str, kind: &str, source: Option<&str>) {
    let database =
        Connection::open(profile.join("opencodex-cache/opencodex-cache.sqlite")).unwrap();
    let path = profile.join(id);
    database
        .execute(
            "INSERT INTO projects (id,source_id,source_key,path,kind,default_name,
             created_at,updated_at,last_seen_at) VALUES (?1,?2,?3,?4,?5,?6,
             '2025-01-01','2025-01-01','2025-01-01')",
            params![
                id,
                source,
                source.unwrap_or("orphan"),
                path.to_str().unwrap(),
                kind,
                name
            ],
        )
        .unwrap();
}
