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
