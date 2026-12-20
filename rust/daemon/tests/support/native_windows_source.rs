use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::native_chat::git;
use super::{
    Application, TemporaryProfile, boot, checked, open_project, prepare_launchers, rejected,
};

const SOURCE_TIMEOUT: Duration = Duration::from_secs(30);

#[test]
fn test_windows_source_files_should_round_trip_utf8_and_reject_a_stale_revision() {
    let mut fixture = Fixture::open();
    let target = |path| {
        json!({"workspaceId":fixture.primary["id"],"workspacePath":fixture.primary["path"],
        "projectId":fixture.project["id"],"sourceId":fixture.source,"path":path})
    };
    let root = target("");
    let file = target("notes.txt");
    let listed = fixture.request(json!({"type":"workspaceFiles.list","target":root}));
    assert_eq!(listed["ok"], true, "{listed}");
    assert!(
        listed["value"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["name"] == "notes.txt")
    );
    let opened = fixture.request(json!({"type":"workspaceFiles.read","target":file}));
    assert_eq!(opened["value"]["content"], "Original\n", "{opened}");

    let changed = "Révision 𐐈\n";
    let save = |content| {
        json!({"type":"workspaceFiles.save","target":file,
        "revision":opened["value"]["revision"],"bom":false,"content":content})
    };
    let saved = fixture.request(save(changed));
    assert_eq!(saved["ok"], true, "{saved}");
    assert_eq!(saved["value"]["content"], changed);
    let stale = fixture.request(save("Stale changes\n"));
    assert_eq!(stale["code"], "conflict", "{stale}");
    let disk = fs::read_to_string(fixture.checkout.join("notes.txt")).unwrap();
    assert_eq!(disk.replace("\r\n", "\n"), changed);
    fixture.app.expect_clean_shutdown();
}

#[test]
fn test_windows_worktree_journals_should_recover_receipts_and_preserve_repository_links() {
    let mut fixture = Fixture::open();
    let original = fixture.root.join("w1");
    let moved = fixture.root.join("w2");
    let repo_after = fixture.root.join("p2");
    let project = fixture.project["id"].clone();
    let source = fixture.source.clone();
    let primary = fixture.primary["id"].clone();

    fixture.disconnect_after("create");
    fixture.reject(
        json!({"type":"projectWorkspaces.create","input":{
            "projectId":project,"sourceId":source,"destinationPath":original,
            "start":{"mode":"newBranch","branchName":"fixture-branch","startPoint":"HEAD"}
        }}),
        "disconnected",
    );
    assert!(original.join(".git").is_file());
    let pending =
        fixture.request(json!({"type":"projectWorkspaces.creations.list","projectId":project}));
    assert_eq!(pending[0]["state"], "uncertain", "{pending}");
    fixture.restart();
    let workspace = fixture.request(
        json!({"type":"projectWorkspaces.creations.reconcile","creationId":pending[0]["id"]}),
    );
    assert_eq!(workspace["path"], original.to_str().unwrap());
    let workspace_id = &workspace["id"];

    fixture.disconnect_after("move");
    fixture.reject(
        json!({"type":"projectWorkspaces.move","input":{
            "projectId":project,"sourceId":source,"workspaceId":workspace_id,
            "expectedPath":original,"destinationPath":moved
        }}),
        "disconnected",
    );
    assert!(!original.exists() && moved.join(".git").is_file());
    let pending =
        fixture.request(json!({"type":"projectWorkspaces.moves.list","projectId":project}));
    assert!(pending[0]["gitExitCode"].is_null(), "{pending}");
    fixture.restart();
    fixture.request(json!({"type":"projectWorkspaces.moves.reconcile","moveId":pending[0]["id"]}));
    assert_eq!(
        fixture.workspace(workspace_id)["path"],
        moved.to_str().unwrap()
    );

    fixture.request(json!({"type":"projectWorkspaces.move","input":{
        "projectId":project,"sourceId":source,"workspaceId":primary,
        "expectedPath":fixture.checkout,"destinationPath":repo_after
    }}));
    assert_eq!(
        fixture.workspace(&primary)["path"],
        repo_after.to_str().unwrap()
    );
    assert!(!fixture.checkout.exists() && repo_after.join(".git").is_dir());
    let common = git(
        &moved,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    );
    assert!(
        Path::new(&common).canonicalize().unwrap()
            == repo_after.join(".git").canonicalize().unwrap()
    );

    let manual = fixture.root.join("w3");
    fs::rename(&moved, &manual).unwrap();
    let relocate = json!({"type":"projectWorkspaces.relocate","projectId":project,
        "sourceId":source,"workspaceId":workspace_id,"destinationPath":manual,"confirmIdentity":true});
    fixture.reject(relocate.clone(), "Repair the Git worktree links");
    git(
        &repo_after,
        &["worktree", "repair", manual.to_str().unwrap()],
    );
    fixture.request(relocate);
    assert_eq!(
        fixture.workspace(workspace_id)["path"],
        manual.to_str().unwrap()
    );

    fs::write(manual.join("dirty.txt"), "Keep until removal is reviewed").unwrap();
    let remove = |force| {
        json!({"type":"projectWorkspaces.remove","projectId":project,
        "sourceId":source,"workspaceId":workspace_id,"expectedPath":manual,"force":force})
    };
    fixture.reject(remove(false), "Save or remove");
    assert!(manual.join("dirty.txt").is_file());
    fixture.disconnect_after("remove");
    fixture.reject(remove(true), "disconnected");
    assert!(!manual.exists());
    let pending =
        fixture.request(json!({"type":"projectWorkspaces.removals.list","projectId":project}));
    assert!(pending[0]["gitExitCode"].is_null(), "{pending}");
    fixture.restart();
    fixture.request(
        json!({"type":"projectWorkspaces.removals.reconcile","removalId":pending[0]["id"]}),
    );
    assert!(fixture.workspace(workspace_id)["removedAt"].is_string());
    assert!(repo_after.join("notes.txt").is_file());
    fixture.app.expect_clean_shutdown();
}

#[test]
fn test_windows_source_should_dispatch_scheduled_removal_after_a_daemon_restart() {
    let mut fixture = Fixture::open();
    let path = fixture.root.join("queued");
    let project = fixture.project["id"].clone();
    let source = fixture.source.clone();
    let workspace = fixture.request(json!({"type":"projectWorkspaces.create","input":{
        "projectId":project,"sourceId":source,"destinationPath":path,
        "start":{"mode":"newBranch","branchName":"queued-removal","startPoint":"HEAD"}
    }}));

    fixture.restart();
    fixture.request(json!({"type":"projectWorkspaces.remove","deferred":true,
        "projectId":project,"sourceId":source,"workspaceId":workspace["id"],"expectedPath":path}));
    let list = json!({"type":"projectWorkspaces.removals.list","projectId":project});
    let deadline = Instant::now() + SOURCE_TIMEOUT;
    loop {
        let pending = fixture.request(list.clone());
        if pending == json!([]) {
            break;
        }
        assert!(pending[0]["blockedReason"].is_null(), "{pending}");
        assert!(
            Instant::now() < deadline,
            "Scheduled removal remained pending: {pending}"
        );
        thread::sleep(Duration::from_millis(50));
    }
    assert!(fixture.workspace(&workspace["id"])["removedAt"].is_string());
    assert!(!path.exists());
    fixture.app.expect_clean_shutdown();
}

struct Fixture {
    app: Application,
    profile: TemporaryProfile,
    environment: Vec<(OsString, OsString)>,
    root: PathBuf,
    checkout: PathBuf,
    source: String,
    project: Value,
    primary: Value,
    id: u64,
}

impl Fixture {
    /// Registers a custom source whose app-server fixture runs real Git and PowerShell on Windows.
    fn open() -> Self {
        let profile = TemporaryProfile::new();
        let mut environment = prepare_launchers(&profile.0);
        let root = profile.0.join("win-native").join("filesystem");
        let checkout = root.join("p");
        fs::create_dir_all(&checkout).unwrap();
        fs::write(checkout.join("notes.txt"), "Original\n").unwrap();
        git(&checkout, &["init", "-b", "main"]);
        git(&checkout, &["add", "--", "notes.txt"]);
        let tree = git(&checkout, &["write-tree"]);
        let commit = git(
            &checkout,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit-tree",
                &tree,
                "-m",
                "Fixture",
            ],
        );
        git(&checkout, &["update-ref", "refs/heads/main", &commit]);

        let launcher = profile.0.join("bin/custom-source.exe");
        let helper_dir = profile.0.join("source-files");
        let platform = if std::env::consts::ARCH == "aarch64" {
            "win32-arm64"
        } else {
            "win32-x64"
        };
        let platform_dir = helper_dir.join(platform);
        fs::create_dir_all(&platform_dir).unwrap();
        // CI can exercise the same engine through the small launcher before packaging the helper.
        let helper = std::env::var_os("OPENCODEX_TEST_WINDOWS_FILE_HELPER")
            .map_or_else(|| launcher.clone(), PathBuf::from);
        fs::copy(helper, platform_dir.join("opencodex-files.exe")).unwrap();
        environment.extend([
            (
                "OPENCODEX_SOURCE_FILES_DIR".into(),
                helper_dir.into_os_string(),
            ),
            (
                "OPENCODEX_TEST_HELPER_DAEMON".into(),
                env!("CARGO_BIN_EXE_opencodex-daemon").into(),
            ),
        ]);
        let mut app = boot(&profile.0, &environment).with_response_timeout(SOURCE_TIMEOUT);
        let custom = checked(
            &mut app,
            2,
            json!({"type":"sources.create","name":"Native Windows","kind":"custom",
            "settings":{"command":format!("\"{}\" 'native Windows fixture'", launcher.display()), "hasLocalAccess":false}}),
        );
        assert_eq!(custom["codex"]["status"], "ready", "{custom}");
        let source = custom["id"].as_str().unwrap().to_owned();
        let project = open_project(&mut app, 3, &source, checkout.to_str().unwrap());
        let workspaces = checked(
            &mut app,
            4,
            json!({"type":"projectWorkspaces.list","projectId":project["id"]}),
        );
        let primary = workspaces[0].clone();
        assert_eq!(primary["isPrimary"], true, "{workspaces}");
        Self {
            app,
            profile,
            environment,
            root,
            checkout,
            source,
            project,
            primary,
            id: 4,
        }
    }

    /// Uses the next request ID while the source sends events alongside its response.
    fn request(&mut self, request: Value) -> Value {
        self.id += 1;
        checked(&mut self.app, self.id, request)
    }

    /// Waits for a specific denial through the public application request.
    fn reject(&mut self, request: Value, message: &str) {
        self.id += 1;
        rejected(&mut self.app, self.id, request, message);
    }

    /// Reads the exact worktree entry from the persisted project catalogue.
    fn workspace(&mut self, id: &Value) -> Value {
        self.request(json!({"type":"projectWorkspaces.list","projectId":self.project["id"]}))
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == *id)
            .unwrap()
            .clone()
    }

    /// Drops one acknowledgement after the Windows helper has completed its mutation.
    fn disconnect_after(&self, operation: &str) {
        fs::write(self.root.join(format!("disconnect-{operation}")), "").unwrap();
    }

    /// Reloads the persisted profile after the transport has closed.
    fn restart(&mut self) {
        self.app.expect_clean_shutdown();
        self.app = boot(&self.profile.0, &self.environment).with_response_timeout(SOURCE_TIMEOUT);
    }
}
