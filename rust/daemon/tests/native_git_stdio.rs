use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, params};
use serde_json::{Value, json};

#[path = "support/application.rs"]
mod application;
#[path = "support/native_commit_message.rs"]
mod commit_message;
#[path = "support/native_git_exchange.rs"]
mod exchange;
#[allow(dead_code)]
#[path = "support/native_chat.rs"]
mod native_chat;
#[path = "support/native_git_sync.rs"]
mod sync;

use application::{Application, TemporaryProfile};
use native_chat::{git, prepare_profile, until_reply};

#[test]
fn test_native_git_should_commit_only_the_literal_paths_staged_in_the_checkout() {
    let mut fixture = Fixture::open();
    let file = "report[1].txt";
    let other = "report1.txt";
    fs::write(fixture.path.join(file), "first version\n").unwrap();
    fs::write(fixture.path.join(other), "separate file\n").unwrap();

    let staged = fixture.checked(json!({"type":"git.stage","paths":[file]}));
    assert_eq!(staged["stagedFiles"][0]["path"], file);
    assert_eq!(staged["changedFiles"][0]["path"], other);
    let unstaged = fixture.checked(json!({"type":"git.unstage","paths":[file]}));
    assert_eq!(unstaged["stagedFiles"], json!([]));
    assert_eq!(
        fs::read_to_string(fixture.path.join(file)).unwrap(),
        "first version\n"
    );

    fixture.checked(json!({"type":"git.stage","paths":[file]}));
    fs::write(fixture.path.join(file), "working version\n").unwrap();
    let target = json!({"projectId":"project","workspaceId":"workspace","sourceId":fixture.source,
        "workspacePath":fixture.path,"path":file});
    let working = fixture.checked(json!({"type":"workspaceFiles.read","target":target}));
    assert_eq!(working["value"]["content"], "working version\n");
    assert_eq!(working["value"]["readOnly"], false);
    let check = json!({"type":"workspaceFiles.check","target":target,"revision":working["value"]["revision"]});
    assert_eq!(fixture.checked(check.clone())["value"], true);
    assert_eq!(
        fixture.diff(file, "workingTree"),
        json!({
            "originalContent":"first version\n","modifiedContent":null,"issue":null
        })
    );
    assert_eq!(
        fixture.diff(file, "staged"),
        json!({
            "originalContent":"","modifiedContent":"first version\n","issue":null
        })
    );
    fixture.commit("Record selected report");
    assert_eq!(
        git(&fixture.path, &["show", "HEAD:report[1].txt"]),
        "first version"
    );
    let status = fixture.checked(json!({"type":"git.status"}));
    assert_eq!(status["stagedFiles"], json!([]));
    assert_eq!(status["changedFiles"].as_array().unwrap().len(), 2);
    assert_eq!(
        fs::read_to_string(fixture.path.join(file)).unwrap(),
        "working version\n"
    );
    fs::write(fixture.path.join(file), "updated on disk\n").unwrap();
    assert_eq!(fixture.checked(check)["value"], false);
    fixture.app.expect_clean_shutdown();
}

#[test]
fn test_native_git_should_stage_grouped_untracked_directories_from_status() {
    let mut fixture = Fixture::open();
    git(
        &fixture.path,
        &["config", "--local", "status.showUntrackedFiles", "normal"],
    );
    for file in ["reports[1]/nested.txt", "reports1/other.txt", "selected.txt"] {
        let path = fixture.path.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "Fixture content\n").unwrap();
    }

    let status = fixture.checked(json!({"type":"git.status"}));
    let directory = status["changedFiles"]
        .as_array()
        .unwrap()
        .iter()
        .find(|file| file["path"] == "reports[1]/")
        .expect("Git groups files in an untracked directory");
    let selected = json!([directory["path"], "selected.txt"]);

    let staged = fixture.checked(json!({"type":"git.stage","paths": selected}));
    let staged_paths: Vec<_> = staged["stagedFiles"]
        .as_array()
        .unwrap()
        .iter()
        .map(|file| file["path"].as_str().unwrap())
        .collect();
    assert_eq!(staged_paths, ["reports[1]/nested.txt", "selected.txt"]);
    assert_eq!(staged["changedFiles"][0]["path"], "reports1/");
    assert_eq!(staged["changedFiles"].as_array().unwrap().len(), 1);
    fixture.rejected(
        json!({"type":"git.stage","paths":["reports1//"]}),
        "normalized repository-relative",
    );
    let journal = fixture.checked(json!({"type":"logs.list","types":["error"]}));
    assert!(
        journal["logs"].as_array().unwrap().iter().any(|entry| {
            entry["details"]["requestType"] == "git.stage"
                && entry["message"] == "Git requires a normalized repository-relative file path."
        }),
        "the invalid staging request must be recorded in the application journal"
    );
    assert_eq!(
        fixture.checked(json!({"type":"git.status"}))["changedFiles"],
        staged["changedFiles"]
    );
    fixture.app.expect_clean_shutdown();
}

#[test]
fn test_native_git_should_check_saved_commit_protection_in_the_selected_secondary_worktree() {
    let mut fixture = Fixture::open();
    fs::write(fixture.path.join("tracked.txt"), "initial\n").unwrap();
    fixture.checked(json!({"type":"git.stage","paths":["tracked.txt"]}));
    fixture.commit("Initial commit");
    let secondary = fixture.profile.0.join("protected worktree");
    git(
        &fixture.path,
        &[
            "worktree",
            "add",
            "-b",
            "protected",
            secondary.to_str().unwrap(),
        ],
    );
    let db = fixture.database();
    db.execute(
        "INSERT INTO project_workspaces (id, project_id, source_id, source_key, path, is_primary)
        VALUES ('secondary', 'project', ?1, ?1, ?2, 0)",
        params![fixture.source, secondary.to_str()],
    )
    .unwrap();
    db.execute(
        "UPDATE projects SET preferences_json=? WHERE id='project'",
        [json!({"git":{"commitProtectedBranches":["protected"]}}).to_string()],
    )
    .unwrap();
    fs::write(secondary.join("tracked.txt"), "edited\n").unwrap();
    let before = git(&secondary, &["rev-parse", "HEAD"]);
    let result = fixture.checked(
        json!({"type":"git.stage","projectPath":secondary,"workspaceId":"secondary",
        "sourceId":null,"paths":["tracked.txt"]}),
    );
    assert_eq!(result["stagedFiles"][0]["path"], "tracked.txt");

    fixture.rejected(
        json!({"type":"git.commit","projectId":"other-project","workspaceId":"secondary",
        "projectPath":secondary,"message":"Wrong project"}),
        "does not belong",
    );
    fixture.rejected(
        json!({"type":"git.commit","projectId":"project","workspaceId":"secondary",
        "projectPath":fixture.path,"message":"Wrong checkout"}),
        "does not match",
    );
    fixture.rejected(
        json!({"type":"git.commit","projectId":"project","workspaceId":"secondary",
        "projectPath":secondary,"message":"Protected branch"}),
        "protected branch",
    );
    assert_eq!(git(&secondary, &["rev-parse", "HEAD"]), before);
    assert_eq!(git(&secondary, &["show", ":tracked.txt"]), "edited");
    fixture.app.expect_clean_shutdown();
}

#[test]
fn test_native_git_should_paginate_history_and_keep_rename_paths_and_branch_identity() {
    let mut fixture = Fixture::open();
    let original = "old name.txt";
    let renamed = "renamed file.txt";
    fs::write(fixture.path.join(original), "unchanged file\n").unwrap();
    fixture.checked(json!({"type":"git.stage","paths":[original]}));
    fixture.commit("Initial content");
    git(&fixture.path, &["tag", "v1.0.0"]);
    let switched = fixture.checked(json!({"type":"git.branch.create","branchName":"feature/log"}));
    assert_eq!(switched["branchName"], "feature/log");
    fs::rename(fixture.path.join(original), fixture.path.join(renamed)).unwrap();
    fixture.checked(json!({"type":"git.stage","paths":[original,renamed]}));
    fixture.commit("Rename file\n\nPreserve its history.");

    let page = fixture.checked(json!({"type":"git.log","limit":1,"skip":0}));
    assert_eq!(page["hasMore"], true);
    assert_eq!(page["commits"][0]["subject"], "Rename file");
    let details =
        fixture.checked(json!({"type":"git.commit.details","hash":page["commits"][0]["hash"]}));
    assert_eq!(details["message"], "Rename file\n\nPreserve its history.");
    assert_eq!(
        details["files"],
        json!([{"path":renamed,"originalPath":original,"status":"renamed"}])
    );
    let older = fixture.checked(json!({"type":"git.log","limit":1,"skip":1}));
    assert_eq!(older["hasMore"], false);
    assert_eq!(older["commits"][0]["subject"], "Initial content");
    assert_eq!(
        fixture.checked(json!({"type":"git.tag.commitsSince","tagName":"v1.0.0"})),
        1
    );

    let refs = fixture.checked(json!({"type":"git.branches"}));
    assert_eq!(refs[0]["name"], "feature/log");
    assert_eq!(refs[0]["isCurrent"], true);
    let switched =
        fixture.checked(json!({"type":"git.checkout","branchName":"main","branchKind":"local"}));
    assert_eq!(switched["branchName"], "main");
    assert!(fixture.path.join(original).is_file());
    fixture.app.expect_clean_shutdown();
}

#[test]
fn test_native_git_should_refuse_non_text_and_outside_file_comparisons() {
    let mut fixture = Fixture::open();
    let binary = "image.bin";
    let large = "large.text";
    fs::write(fixture.path.join(binary), b"test\0binary").unwrap();
    fs::write(fixture.path.join(large), vec![b'x'; 2 * 1024 * 1024 + 1]).unwrap();
    fixture.checked(json!({"type":"git.stage","paths":[binary,large]}));
    assert_eq!(fixture.diff(binary, "staged")["issue"], "binary");
    assert_eq!(fixture.diff(large, "staged")["issue"], "tooLarge");
    fixture.rejected(
        json!({"type":"git.fileDiff.read","projectId":"project","path":"../unrelated",
        "comparison":"staged"}),
        "repository-relative",
    );
    let target = json!({"projectId":"project","workspaceId":"workspace","sourceId":fixture.source,
        "workspacePath":fixture.path,"path":"../unrelated"});
    let outside = fixture.checked(json!({"type":"workspaceFiles.read","target":target}));
    assert_eq!(outside["code"], "invalidPath");
    fixture.app.expect_clean_shutdown();
}

#[test]
fn test_native_git_should_apply_remote_configuration_without_contacting_the_remote() {
    let mut fixture = Fixture::open();
    let add = json!({"type":"git.remote.upsert","mode":"add","name":"origin","url":"https://first.invalid/repo"});
    assert_eq!(
        fixture.checked(add.clone())["remotes"][0]["fetchUrl"],
        "https://first.invalid/repo"
    );
    fixture.rejected(add, "already exists");
    let updated = fixture.checked(
        json!({"type":"git.remote.upsert","mode":"update","name":"origin",
        "url":"https://updated.invalid/repo"}),
    );
    assert_eq!(
        updated["remotes"][0]["pushUrl"],
        "https://updated.invalid/repo"
    );
    let remotes = fixture.checked(json!({"type":"git.remotes"}));
    assert_eq!(remotes, updated["remotes"]);
    fs::write(fixture.path.join("tracked.txt"), "fixture\n").unwrap();
    fixture.checked(json!({"type":"git.stage","paths":["tracked.txt"]}));
    fixture.commit("Base for tracking branch");
    git(
        &fixture.path,
        &["update-ref", "refs/remotes/origin/review", "HEAD"],
    );
    let switched = fixture
        .checked(json!({"type":"git.checkout","branchName":"origin/review","branchKind":"remote"}));
    assert_eq!(switched["branchName"], "review");
    assert_eq!(switched["upstreamName"], "origin/review");
    assert_eq!(
        fixture.checked(json!({"type":"git.remote.remove","name":"origin"}))["remotes"],
        json!([])
    );
    fixture.app.expect_clean_shutdown();
}

#[test]
fn test_native_git_should_reject_writes_while_the_checkout_has_pending_maintenance() {
    let mut fixture = Fixture::open();
    let destination = fixture.profile.0.join("planned move");
    fixture
        .database()
        .execute(
            "INSERT INTO workspace_moves
        (id,workspace_id,project_id,source_id,primary_workspace_id,project_path,workspace_path,
                destination_path,repository_path,git_directory,expected_head,state,primary_snapshot)
                VALUES ('move','workspace','project',?1,'workspace',?2,?2,?3,?4,?4,'','uncertain','{}')",
            params![
                fixture.source,
                fixture.path.to_str(),
                destination.to_str(),
                fixture.path.join(".git").to_str()
            ],
        )
        .unwrap();
    fs::write(fixture.path.join("work.txt"), "untracked\n").unwrap();
    fixture.rejected(
        json!({"type":"git.stage","paths":["work.txt"]}),
        "pending maintenance",
    );
    fixture.rejected(
        json!({"type":"git.stage","paths":["work.txt"],"workspaceId":null}),
        "pending maintenance",
    );
    assert!(git(&fixture.path, &["ls-files"]).is_empty());
    fixture.app.expect_clean_shutdown();
}

struct Fixture {
    app: Application,
    profile: TemporaryProfile,
    source: String,
    path: PathBuf,
    sequence: u64,
}

impl Fixture {
    /// Builds a fresh checkout through the native API and supplies fixture-only Git identity.
    fn open() -> Self {
        let profile = TemporaryProfile::new();
        let (source, path) = prepare_profile(&profile.0);
        let env = [(
            "OPENCODEX_TEST_GIT_ROOT".into(),
            profile.0.as_os_str().into(),
        )];
        let app = Application::spawn_with_env(&profile.0, &[], true, &env);
        assert_eq!(app.receive()["result"]["defaultSourceId"], source);
        let mut fixture = Self {
            app,
            profile,
            source,
            path: PathBuf::from(path),
            sequence: 1,
        };
        assert_eq!(
            fixture.checked(json!({"type":"git.init"}))["isRepository"],
            true
        );
        configure(&fixture.path);
        fixture
    }

    /// Targets the persisted worktree unless the test supplied a specific context.
    fn request(&mut self, mut request: Value) -> Value {
        let fields = request.as_object_mut().unwrap();
        fields
            .entry("projectPath")
            .or_insert_with(|| json!(self.path));
        fields
            .entry("sourceId")
            .or_insert_with(|| json!(self.source));
        fields
            .entry("workspaceId")
            .or_insert_with(|| json!("workspace"));
        self.sequence += 1;
        self.app.request(self.sequence, request);
        until_reply(&self.app, self.sequence).0
    }

    /// Returns the response of the actual worker-free application request.
    fn checked(&mut self, request: Value) -> Value {
        let mut reply = self.request(request);
        assert_eq!(reply["ok"], true, "{reply}");
        reply["result"].take()
    }

    /// Asserts that a rejected operation reported the reason through the application protocol.
    fn rejected(&mut self, request: Value, reason: &str) {
        let reply = self.request(request);
        assert_eq!(reply["ok"], false, "{reply}");
        assert!(reply.to_string().contains(reason), "{reply}");
    }

    /// Reads the diff through the same workspace and project envelope as the renderer.
    fn diff(&mut self, file: &str, comparison: &str) -> Value {
        self.checked(json!({"type":"git.fileDiff.read","projectId":"project","path":file,"comparison":comparison}))
    }

    /// Commits the selected index in the disposable test repository.
    fn commit(&mut self, message: &str) {
        assert_eq!(
            self.checked(json!({"type":"git.commit","projectId":"project","message":message}))["ok"],
            true
        );
    }

    /// Opens the test profile cache for fixtures that predate the new Git implementation.
    fn database(&self) -> Connection {
        Connection::open(
            self.profile
                .0
                .join("opencodex-cache/opencodex-cache.sqlite"),
        )
        .unwrap()
    }
}

/// Keeps commits deterministic and separate from user Git author configuration.
fn configure(path: &Path) {
    git(path, &["symbolic-ref", "HEAD", "refs/heads/main"]);
    git(path, &["config", "--local", "user.name", "Fixture"]);
    git(
        path,
        &["config", "--local", "user.email", "fixture@example.invalid"],
    );
    git(path, &["config", "--local", "commit.gpgSign", "false"]);
}
