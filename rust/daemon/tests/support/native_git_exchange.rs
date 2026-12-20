use std::fs;
use std::path::PathBuf;

use serde_json::{Value, json};

use super::{Fixture, configure, git};

#[test]
fn test_native_git_should_keep_the_target_and_index_after_a_merge_conflict() {
    let mut fixture = Fixture::open();
    commit_file(&mut fixture, "shared.txt", "Initial", "Common ancestor");
    fixture.checked(json!({"type":"git.branch.create","branchName":"topic"}));
    commit_file(&mut fixture, "shared.txt", "Topic", "Change in topic");
    let topic = git(&fixture.path, &["rev-parse", "HEAD"]);
    fixture.checked(json!({"type":"git.checkout","branchKind":"local","branchName":"main"}));
    commit_file(
        &mut fixture,
        "shared.txt",
        "Main",
        "Conflicting change in main",
    );
    fixture.checked(json!({"type":"git.checkout","branchKind":"local","branchName":"topic"}));
    fs::write(fixture.path.join("draft.txt"), "Keep this draft").unwrap();

    let merge = json!({"type":"git.merge.to","targetBranchName":"main"});
    fixture.rejected(merge.clone(), "uncommitted changes");
    assert_eq!(git(&fixture.path, &["branch", "--show-current"]), "topic");
    assert_eq!(
        fs::read_to_string(fixture.path.join("draft.txt")).unwrap(),
        "Keep this draft"
    );
    fs::remove_file(fixture.path.join("draft.txt")).unwrap();
    fixture.rejected(merge, "CONFLICT");
    let conflicted = fixture.checked(json!({"type":"git.status"}));
    assert_eq!(conflicted["branchName"], "main");
    assert_eq!(conflicted["changedFiles"][0]["status"], "conflicted");
    assert_eq!(git(&fixture.path, &["rev-parse", "MERGE_HEAD"]), topic);

    git(&fixture.path, &["merge", "--abort"]);
    let remote_file = git(&fixture.path, &["show", "HEAD:shared.txt"]);
    assert_eq!(remote_file, "Main");
    fixture.checked(json!({"type":"git.branch.create","branchName":"clean-topic"}));
    commit_file(
        &mut fixture,
        "new.txt",
        "Second branch",
        "Add separate file",
    );
    fixture.checked(json!({"type":"git.checkout","branchKind":"local","branchName":"main"}));
    let status = fixture.checked(json!({"type":"git.merge","branchName":"clean-topic"}));
    assert_eq!(status["branchName"], "main");
    assert_eq!(status["changedFiles"], json!([]));
    assert_eq!(
        git(&fixture.path, &["show", "HEAD:new.txt"]),
        "Second branch"
    );
    fixture.app.expect_clean_shutdown();
}

#[test]
fn test_native_git_should_publish_fetch_push_and_pull_using_the_selected_source() {
    let mut fixture = Fixture::open();
    commit_file(&mut fixture, "local.txt", "Initial", "Publishable commit");
    let origin = bare_remote(&mut fixture, "origin");
    let favorite = bare_remote(&mut fixture, "favorite");
    git(&fixture.path, &["config", "remote.pushDefault", "favorite"]);
    let published = fixture.checked(json!({"type":"git.branch.publish"}));
    assert_eq!(published["upstreamName"], "favorite/main");
    assert_eq!(
        published["synchronization"]["target"],
        json!({"remoteName":"favorite","branchName":"main"})
    );
    assert!(git(&origin, &["for-each-ref", "refs/heads"]).is_empty());

    commit_file(&mut fixture, "local.txt", "Pushed version", "Second commit");
    assert_eq!(fixture.checked(json!({"type":"git.push"}))["aheadCount"], 0);
    assert_eq!(
        git(&favorite, &["show", "refs/heads/main:local.txt"]),
        "Pushed version"
    );

    let other = fixture.profile.0.join("other checkout");
    git(
        &fixture.profile.0,
        &[
            "clone",
            "-q",
            favorite.to_str().unwrap(),
            other.to_str().unwrap(),
        ],
    );
    configure(&other);
    fs::write(other.join("local.txt"), "Remote version").unwrap();
    git(&other, &["commit", "-qam", "Remote commit"]);
    git(&other, &["push", "origin", "main"]);

    let fetched = fixture.checked(json!({"type":"git.fetch"}));
    assert_eq!(fetched["behindCount"], 1);
    assert_eq!(
        fs::read_to_string(fixture.path.join("local.txt")).unwrap(),
        "Pushed version"
    );
    let pulled = fixture.checked(json!({"type":"git.pull"}));
    assert_eq!(pulled["behindCount"], 0);
    assert_eq!(
        git(&fixture.path, &["show", "HEAD:local.txt"]),
        "Remote version"
    );
    fixture.app.expect_clean_shutdown();
}

#[test]
fn test_native_git_should_sync_tags_and_constrain_a_forced_push_to_the_selected_tag() {
    let mut fixture = Fixture::open();
    commit_file(
        &mut fixture,
        "tracked.txt",
        "Initial",
        "Tag initial content",
    );
    let original = git(&fixture.path, &["rev-parse", "HEAD"]);
    git(&fixture.path, &["branch", "release"]);
    let tags = fixture.checked(json!({"type":"git.tag.create","tagName":" release "}));
    assert_eq!(tags["remoteName"], Value::Null);
    assert_eq!(tag(&tags, "release")["syncStatus"], "unknown");
    fixture.rejected(
        json!({"type":"git.tag.create","tagName":"--help"}),
        "cannot start with a dash",
    );

    let remote = bare_remote(&mut fixture, "origin");
    let local = fixture.checked(json!({"type":"git.tags"}));
    assert_eq!(tag(&local, "release")["syncStatus"], "local-only");
    let push = json!({"type":"git.tag.push","tagName":"release","force":false});
    let synced = fixture.checked(push.clone());
    assert_eq!(tag(&synced, "release")["syncStatus"], "synced");
    assert_eq!(tag(&synced, "release")["remoteTargetHash"], original);

    commit_file(&mut fixture, "tracked.txt", "Next", "Tag newer content");
    git(
        &fixture.path,
        &[
            "push",
            "--force",
            "origin",
            "HEAD:refs/tags/release",
            "HEAD:refs/tags/remote-only",
        ],
    );
    let diverged = fixture.checked(json!({"type":"git.tags"}));
    assert_eq!(tag(&diverged, "release")["syncStatus"], "diverged");
    assert!(
        diverged["tags"]
            .as_array()
            .unwrap()
            .iter()
            .all(|tag| tag["name"] != "remote-only")
    );
    fixture.rejected(push, "already exists");
    fixture.checked(json!({"type":"git.tag.push","tagName":"release","force":true}));
    assert_eq!(git(&remote, &["rev-parse", "refs/tags/release"]), original);
    assert_ne!(
        git(&remote, &["rev-parse", "refs/tags/remote-only"]),
        original
    );

    let fetched = fixture.checked(json!({"type":"git.tags.fetch"}));
    assert_eq!(fetched["warning"], Value::Null, "{fetched}");
    assert_eq!(tag(&fetched, "remote-only")["syncStatus"], "synced");
    fixture.checked(json!({"type":"git.tag.create","tagName":"second-local"}));
    let pushed = fixture.checked(json!({"type":"git.tags.push"}));
    assert_eq!(tag(&pushed, "second-local")["syncStatus"], "synced");

    git(&fixture.path, &["config", "remote.pushDefault", "missing"]);
    let unavailable = fixture.checked(json!({"type":"git.tags"}));
    assert_eq!(unavailable["remoteName"], Value::Null);
    assert_eq!(
        unavailable["remoteError"],
        "The preferred Git remote no longer exists."
    );
    assert_eq!(tag(&unavailable, "release")["syncStatus"], "unknown");
    fixture.app.expect_clean_shutdown();
}

/// Creates a network-free Git destination in the test profile.
pub(super) fn bare_remote(fixture: &mut Fixture, name: &str) -> PathBuf {
    let directory = fixture.profile.0.join(format!("{name} bare repo"));
    fs::create_dir(&directory).unwrap();
    git(
        &directory,
        &["init", "--bare", "--initial-branch=main", "-q"],
    );
    #[cfg(windows)]
    git(&directory, &["config", "--local", "core.longpaths", "true"]);
    fixture.checked(json!({"type":"git.remote.upsert","name":name,"url":directory}));
    directory
}

/// Adds exactly this fixture file through the normal staging and commit entry points.
pub(super) fn commit_file(fixture: &mut Fixture, file: &str, content: &str, message: &str) {
    fs::write(fixture.path.join(file), content).unwrap();
    fixture.checked(json!({"type":"git.stage","paths":[file]}));
    fixture.commit(message);
}

/// Finds a tag independently of Git's date sort order.
fn tag<'a>(list: &'a Value, name: &str) -> &'a Value {
    list["tags"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tag| tag["name"] == name)
        .unwrap_or_else(|| panic!("missing tag {name} in {list}"))
}
