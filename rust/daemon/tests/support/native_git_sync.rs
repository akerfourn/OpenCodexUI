use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::exchange::{bare_remote, commit_file};
use super::{Application, Fixture, configure, git};

#[test]
fn test_native_sync_should_resume_the_same_rebase_after_restarting_the_daemon() {
    let mut fixture = Fixture::open();
    commit_file(&mut fixture, "shared.txt", "Base\n", "Common source");
    let remote = bare_remote(&mut fixture, "origin");
    let first = sync(
        &mut fixture,
        json!({"type":"git.sync.simple","direction":"push"}),
    );
    assert_eq!(first["outcome"], "synchronized", "{first}");
    assert_eq!(first["inspection"]["status"]["upstreamName"], "origin/main");
    let peer = clone_peer(&fixture, &remote);
    commit_file(&mut fixture, "shared.txt", "Local edit\n", "Local edit");
    let remote_head = push_file(&peer, "shared.txt", "Remote edit\n", "Remote edit", false);

    let simple = sync(
        &mut fixture,
        json!({"type":"git.sync.simple","direction":"pull"}),
    );
    assert_eq!(simple["issue"], "advancedRequired", "{simple}");
    let plan = plan(&mut fixture, "rebase");
    assert_eq!(plan["action"], "rebase");
    assert_eq!(plan["remoteHead"], remote_head);
    let review = sync(&mut fixture, json!({"type":"git.sync.execute","plan":plan}));
    assert_eq!(review["outcome"], "conflicts", "{review}");
    let operation = &review["inspection"]["operation"];
    assert_eq!(operation["kind"], "rebase");
    assert_eq!(operation["branchName"], "main");
    assert_eq!(operation["conflicts"], json!(["shared.txt"]));

    fixture.app.expect_clean_shutdown();
    fixture.app = Application::spawn_with_env(
        &fixture.profile.0,
        &[],
        true,
        &[(
            "OPENCODEX_TEST_GIT_ROOT".into(),
            fixture.profile.0.as_os_str().into(),
        )],
    );
    assert_eq!(fixture.app.receive()["ok"], true);
    let recovered = sync(&mut fixture, json!({"type":"git.sync.inspect"}));
    assert_eq!(recovered["inspection"]["operation"], *operation);
    let wrong = json!({"kind":"rebase","fingerprint":"stale"});
    let refused = sync(
        &mut fixture,
        json!({"type":"git.sync.abort","operation":wrong}),
    );
    assert_eq!(refused["issue"], "reviewChanged");
    let pending = sync(
        &mut fixture,
        json!({"type":"git.sync.continue","operation":operation}),
    );
    assert_eq!(pending["outcome"], "conflicts", "{pending}");

    fs::write(fixture.path.join("shared.txt"), "Reviewed resolution\n").unwrap();
    let resolved = sync(
        &mut fixture,
        json!({"type":"git.sync.resolve","operation":operation,"path":"shared.txt"}),
    );
    assert_eq!(
        resolved["inspection"]["operation"]["conflicts"],
        json!([]),
        "{resolved}"
    );
    let continued = sync(
        &mut fixture,
        json!({"type":"git.sync.continue","operation":operation}),
    );
    assert_eq!(continued["outcome"], "continued", "{continued}");
    assert_eq!(continued["inspection"]["operation"], Value::Null);
    assert_eq!(git(&remote, &["rev-parse", "refs/heads/main"]), remote_head);
    assert_eq!(
        git(&fixture.path, &["show", "HEAD:shared.txt"]),
        "Reviewed resolution"
    );
    let pushed = sync(
        &mut fixture,
        json!({"type":"git.sync.simple","direction":"push"}),
    );
    assert_eq!(pushed["outcome"], "synchronized", "{pushed}");
    assert_eq!(
        git(&remote, &["show", "refs/heads/main:shared.txt"]),
        "Reviewed resolution"
    );
    fixture.app.expect_clean_shutdown();
}

#[test]
fn test_native_sync_should_block_an_ignored_file_collision_and_a_stale_review() {
    let mut fixture = Fixture::open();
    commit_file(
        &mut fixture,
        ".gitignore",
        "state.txt\n",
        "Ignore local state",
    );
    let remote = bare_remote(&mut fixture, "origin");
    fixture.checked(json!({"type":"git.branch.publish"}));
    let peer = clone_peer(&fixture, &remote);
    let remote_head = push_file(
        &peer,
        "state.txt",
        "Incoming tracked state\n",
        "Incoming state",
        true,
    );
    let original = git(&fixture.path, &["rev-parse", "HEAD"]);
    fs::write(fixture.path.join("state.txt"), "Keep local state").unwrap();

    let blocked = sync(&mut fixture, plan_request("merge"));
    assert_eq!(blocked["issue"], "untrackedCollision", "{blocked}");
    assert_eq!(blocked["details"], "state.txt");
    assert_eq!(git(&fixture.path, &["rev-parse", "HEAD"]), original);
    assert_eq!(
        fs::read_to_string(fixture.path.join("state.txt")).unwrap(),
        "Keep local state"
    );
    assert!(git(&fixture.path, &["for-each-ref", "refs/opencodexui/sync/"]).is_empty());

    fs::remove_file(fixture.path.join("state.txt")).unwrap();
    let reviewed = plan(&mut fixture, "merge");
    assert_eq!(reviewed["action"], "fastForward");
    commit_file(
        &mut fixture,
        "later.txt",
        "New local edit",
        "Added after review",
    );
    let local = git(&fixture.path, &["rev-parse", "HEAD"]);
    let stale = sync(
        &mut fixture,
        json!({"type":"git.sync.execute","plan":reviewed}),
    );
    assert_eq!(stale["issue"], "reviewChanged", "{stale}");
    assert_eq!(git(&fixture.path, &["rev-parse", "HEAD"]), local);
    assert_eq!(git(&remote, &["rev-parse", "refs/heads/main"]), remote_head);
    assert!(git(&fixture.path, &["for-each-ref", "refs/opencodexui/sync/"]).is_empty());

    fixture
        .database()
        .execute(
            "UPDATE projects SET preferences_json=? WHERE id='project'",
            [json!({"git":{"commitProtectedBranches":["main"]}}).to_string()],
        )
        .unwrap();
    let protected = sync(&mut fixture, plan_request("merge"));
    assert_eq!(protected["issue"], "protectedBranch", "{protected}");
    fixture.app.expect_clean_shutdown();
}

#[test]
fn test_native_sync_should_exchange_with_the_reviewed_push_endpoint_only() {
    let mut fixture = Fixture::open();
    commit_file(&mut fixture, "base.txt", "Common root", "Common root");
    let origin = bare_remote(&mut fixture, "origin");
    let push_remote = bare_remote(&mut fixture, "backup");
    fixture.checked(json!({"type":"git.branch.publish"}));
    let original = git(&origin, &["rev-parse", "refs/heads/main"]);
    git(&fixture.path, &["push", "backup", "main"]);
    git(
        &fixture.path,
        &[
            "remote",
            "set-url",
            "--push",
            "origin",
            push_remote.to_str().unwrap(),
        ],
    );
    let peer = clone_peer(&fixture, &push_remote);
    commit_file(&mut fixture, "here.txt", "Local branch", "Local branch");
    let incoming = push_file(&peer, "there.txt", "Remote branch", "Remote branch", false);

    let configured = sync(
        &mut fixture,
        json!({"type":"git.sync.configure","branchName":"main","favoriteRemote":"origin"}),
    );
    assert_eq!(configured["outcome"], "inspected", "{configured}");
    let reviewed = plan(&mut fixture, "merge");
    assert_eq!(reviewed["action"], "merge");
    assert_eq!(reviewed["pushUrl"], push_remote.to_str().unwrap());
    assert_eq!(reviewed["remoteHead"], incoming);
    let result = sync(
        &mut fixture,
        json!({"type":"git.sync.execute","plan":reviewed}),
    );
    assert_eq!(result["outcome"], "synchronized", "{result}");
    assert_eq!(git(&origin, &["rev-parse", "refs/heads/main"]), original);
    assert_eq!(
        git(&push_remote, &["show", "refs/heads/main:here.txt"]),
        "Local branch"
    );
    assert_eq!(
        git(&push_remote, &["show", "refs/heads/main:there.txt"]),
        "Remote branch"
    );
    assert!(git(&fixture.path, &["for-each-ref", "refs/opencodexui/sync/"]).is_empty());
    fixture.app.expect_clean_shutdown();
}

/// Sends a production synchronization request to the persisted project and checkout.
fn sync(fixture: &mut Fixture, mut request: Value) -> Value {
    request["projectId"] = json!("project");
    fixture.checked(request)
}

/// Builds the explicit review request used by the Git dialog.
fn plan_request(strategy: &str) -> Value {
    json!({"type":"git.sync.plan","strategy":strategy,
        "target":{"remoteName":"origin","branchName":"main","setUpstream":false}})
}

/// Returns the review only when the daemon found a valid and clean plan.
fn plan(fixture: &mut Fixture, strategy: &str) -> Value {
    let result = sync(fixture, plan_request(strategy));
    assert_eq!(result["outcome"], "planned", "{result}");
    result["plan"].clone()
}

/// Clones a disposable peer used to advance the local test remote.
fn clone_peer(fixture: &Fixture, remote: &Path) -> PathBuf {
    let peer = fixture.profile.0.join("peer");
    git(
        &fixture.profile.0,
        &[
            "clone",
            "-q",
            remote.to_str().unwrap(),
            peer.to_str().unwrap(),
        ],
    );
    configure(&peer);
    peer
}

/// Publishes one peer commit without contacting a network service.
fn push_file(peer: &Path, file: &str, contents: &str, message: &str, ignored: bool) -> String {
    fs::write(peer.join(file), contents).unwrap();
    let args: &[&str] = if ignored {
        &["add", "-f", "--", file]
    } else {
        &["add", "--", file]
    };
    git(peer, args);
    git(peer, &["commit", "-qm", message]);
    git(peer, &["push", "origin", "main"]);
    git(peer, &["rev-parse", "HEAD"])
}
