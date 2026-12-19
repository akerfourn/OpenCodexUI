use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::Connection;
use serde_json::{Value, json};

use super::{
    Application, CODEX_COMMAND, PROJECT_PATH, TemporaryProfile, boot, checked, create_ssh,
    fixture_files::link_directory, open_project, prepare_launchers,
};

#[test]
fn test_remote_files_should_keep_grants_and_mutations_on_the_selected_source() {
    let mut fixture = Fixture::open();
    let ssh = create_ssh(&mut fixture.app, 2, "first.invalid");
    let other = if cfg!(windows) {
        checked(
            &mut fixture.app,
            3,
            json!({"type":"sources.create","kind":"wsl","name":"WSL fixture",
                "settings":{"distro":"Fixture Linux","codexCommand":CODEX_COMMAND}}),
        )
    } else {
        create_ssh(&mut fixture.app, 3, "second.invalid")
    };
    fixture.id = 3;
    let first = fixture.workspace(&ssh);
    let second = fixture.workspace(&other);
    let other_host = if cfg!(windows) {
        "wsl-second"
    } else {
        "ssh-second"
    };
    for (host, text) in [("ssh-first", "SSH project"), (other_host, "Other project")] {
        let root = fixture.checkout(host);
        fs::write(root.join("notes.txt"), text).unwrap();
        let outside = fixture.filesystem(host).join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("entry.txt"), format!("{text} external")).unwrap();
        link_directory(&root.join("external"), &outside);
    }

    let root = Fixture::target(&first, "");
    let listed = fixture.request(json!({"type":"workspaceFiles.list","target":root}));
    assert_eq!(listed["ok"], true, "{listed}");
    assert!(
        listed["value"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["name"] == "notes.txt")
    );
    let link = Fixture::target(&first, "external");
    let inspected = fixture.request(json!({"type":"workspaceFiles.linkAccess","target":link}));
    assert_eq!(
        inspected["value"],
        json!({"destination":"/outside","access":"denied","external":true})
    );
    let first_file = Fixture::target(&first, "external/entry.txt");
    let injected = fixture.request(json!({
        "type":"workspaceFiles.read","target":first_file,
        "grants":[{"destination":"/outside","access":"readWrite"}]
    }));
    assert_eq!(injected["code"], "accessDenied", "{injected}");
    let changed = fixture.request(json!({
        "type":"workspaceFiles.setLinkAccess","target":link,"destination":"/outside","access":"readOnly"
    }));
    assert_eq!(changed["value"]["access"], "readOnly", "{changed}");
    let authorized = fixture.request(json!({"type":"workspaceFiles.read","target":first_file}));
    assert_eq!(authorized["value"]["content"], "SSH project external");
    assert_eq!(authorized["value"]["readOnly"], true);
    let second_file = Fixture::target(&second, "external/entry.txt");
    let unrelated = fixture.request(json!({"type":"workspaceFiles.read","target":second_file}));
    assert_eq!(unrelated["code"], "accessDenied", "{unrelated}");

    let notes = Fixture::target(&first, "notes.txt");
    let open = fixture.request(json!({"type":"workspaceFiles.read","target":notes}));
    assert_eq!(open["value"]["content"], "SSH project");
    let text = "Contenu écrit sur SSH.\n".repeat(4_000);
    let saved = fixture.request(json!({
        "type":"workspaceFiles.save","target":notes,"revision":open["value"]["revision"],
        "content":text,"bom":false
    }));
    assert_eq!(saved["ok"], true, "{}", saved["details"]);
    assert_eq!(saved["value"]["content"], text);
    let stale = fixture.request(json!({
        "type":"workspaceFiles.check","target":notes,"revision":open["value"]["revision"]
    }));
    assert_eq!(stale, json!({"ok":true,"value":false}));
    assert_eq!(
        fs::read_to_string(fixture.checkout(other_host).join("notes.txt")).unwrap(),
        "Other project"
    );

    let copy = fixture.request(json!({
        "type":"workspaceFiles.copy","target":notes,"destinationPath":"","name":"copy.txt"
    }));
    assert_eq!(copy, json!({"ok":true,"value":{"path":"copy.txt"}}));
    let copied = Fixture::target(&first, "copy.txt");
    let renamed = fixture
        .request(json!({"type":"workspaceFiles.rename","target":copied,"name":"renamed.txt"}));
    assert_eq!(renamed, json!({"ok":true,"value":{"path":"renamed.txt"}}));
    let renamed = Fixture::target(&first, "renamed.txt");
    let removed = fixture.request(json!({"type":"workspaceFiles.delete","target":renamed}));
    assert_eq!(removed, json!({"ok":true,"value":{"path":"renamed.txt"}}));
    assert!(!fixture.checkout("ssh-first").join("renamed.txt").exists());
    assert!(!fixture.checkout(other_host).join("copy.txt").exists());

    fs::write(
        fixture.filesystem(other_host).join("generated.png"),
        b"\x89PNG\r\n\x1a\n",
    )
    .unwrap();
    let image = fixture.request(json!({
        "type":"images.read","sourceId":other["id"],"path":"/generated.png","projectPath":null
    }));
    assert_eq!(
        image["value"]["dataUrl"],
        "data:image/png;base64,iVBORw0KGgo="
    );
    fixture.app.expect_clean_shutdown();
}

#[test]
fn test_remote_files_should_reinstall_a_missing_helper_and_reopen_after_a_lost_save_reply() {
    let mut fixture = Fixture::open();
    let source = create_ssh(&mut fixture.app, 2, "first.invalid");
    fixture.id = 2;
    let context = fixture.workspace(&source);
    let notes = Fixture::target(&context, "notes.txt");
    let file = fixture.checkout("ssh-first").join("notes.txt");
    fs::write(&file, "Before\n").unwrap();
    let read = json!({"type":"workspaceFiles.read","target":notes});
    let original = fixture.request(read.clone());
    assert_eq!(original["value"]["content"], "Before\n", "{original}");

    let runtime = fixture
        .filesystem("ssh-first")
        .join("home/fixture/.codex/opencodexui-files");
    let executable = fs::read_dir(runtime)
        .unwrap()
        .map(Result::unwrap)
        .find(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("opencodex-files-")
        })
        .unwrap()
        .path();
    fs::remove_file(&executable).unwrap();
    let recovered = fixture.request(read.clone());
    assert_eq!(recovered, original);
    assert!(executable.is_file());

    fs::write(
        fixture
            .filesystem("ssh-first")
            .join("drop-file-acknowledgement"),
        "",
    )
    .unwrap();
    let save = json!({
        "type":"workspaceFiles.save","target":notes,"revision":original["value"]["revision"],
        "content":"After\n","bom":false
    });
    let incomplete = fixture.request(save.clone());
    assert_eq!(incomplete["code"], "unavailable", "{incomplete}");
    assert_eq!(fs::read_to_string(&file).unwrap(), "After\n");
    fixture.request(json!({"type":"sourceInstances.start","sourceId":source["id"]}));
    let after = fixture.request(read);
    assert_eq!(after["value"]["content"], "After\n", "{after}");
    let stale = fixture.request(save);
    assert_eq!(stale["code"], "conflict", "{stale}");
    fixture.app.expect_clean_shutdown();
}

struct Fixture {
    app: Application,
    profile: TemporaryProfile,
    id: u64,
}

#[test]
fn test_remote_measurements_should_preserve_a_complete_baseline_when_a_later_scan_is_partial() {
    let mut fixture = Fixture::open();
    let source = create_ssh(&mut fixture.app, 2, "first.invalid");
    fixture.id = 2;
    let workspace = fixture.workspace(&source);
    let checkout = fixture.checkout("ssh-first");
    let filesystem = fixture.filesystem("ssh-first");
    let inventory = filesystem.join("fixture-change-inventory.json");
    fs::write(&inventory, json!(["notes.txt"]).to_string()).unwrap();
    let notes = checkout.join("notes.txt");
    fs::write(&notes, "original note").unwrap();
    fs::hard_link(&notes, checkout.join("same note")).unwrap();
    fs::write(checkout.join(".git/internal"), "not part of the checkout").unwrap();
    let outside = filesystem.join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("not measured"), "external data").unwrap();
    link_directory(&checkout.join("linked outside"), &outside);

    let size =
        fixture.request(json!({"type":"projectWorkspaces.diskUsage.read","input":workspace}));
    let expected = fs::metadata(&notes).unwrap().len()
        + fs::metadata(checkout.join("compose.yaml")).unwrap().len();
    assert_eq!(size["logicalBytes"], expected);
    assert_eq!(size["fileCount"], 2);
    assert_eq!(size["skippedLinks"], 1);
    assert_eq!(size["complete"], true);
    assert_eq!(size["sourceId"], source["id"]);

    let request = json!({"type":"projectWorkspaces.changes.read","input":workspace});
    let first = fixture.request(request.clone());
    assert_eq!(first["state"], "checked");
    assert!(first["lastChangedAt"].is_null());
    fs::write(&notes, "longer note with the same Git status").unwrap();
    let changed = fixture.request(request.clone());
    assert_eq!(changed["state"], "checked");
    assert!(changed["lastChangedAt"].is_string());

    let cache = Connection::open(
        fixture
            .profile
            .0
            .join("opencodex-cache/opencodex-cache.sqlite"),
    )
    .unwrap();
    let workspace_id = workspace["workspaceId"].as_str().unwrap();
    let read_checkpoint = || -> (String, String) {
        cache.query_row(
            "SELECT fingerprint,checked_at FROM workspace_change_observations WHERE workspace_id=?",
            [workspace_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        ).unwrap()
    };
    let before = read_checkpoint();
    fs::create_dir(checkout.join("nested repository")).unwrap();
    fs::write(
        &inventory,
        json!(["notes.txt", "nested repository"]).to_string(),
    )
    .unwrap();
    let partial = fixture.request(request);
    assert_eq!(partial["state"], "partial");
    assert_eq!(partial["lastChangedAt"], changed["lastChangedAt"]);
    assert_eq!(read_checkpoint(), before);
    fixture.app.expect_clean_shutdown();
}

/// Configures the fixture transport to run the real Rust source file code.
pub(super) fn file_environment(profile: &Path) -> Vec<(OsString, OsString)> {
    let mut environment = prepare_launchers(profile);
    let artifacts = profile.join("source-file-artifacts");
    fs::create_dir_all(artifacts.join("linux-x64")).unwrap();
    fs::write(
        artifacts.join("linux-x64/opencodex-files"),
        b"Reviewed fixture helper bytes",
    )
    .unwrap();
    environment.extend([
        (
            "OPENCODEX_SOURCE_FILES_DIR".into(),
            artifacts.into_os_string(),
        ),
        (
            "OPENCODEX_TEST_REMOTE_FILE_DAEMON".into(),
            env!("CARGO_BIN_EXE_opencodex-daemon").into(),
        ),
    ]);
    environment
}

impl Fixture {
    /// Starts the real application backend with an isolated deployment and process fixture.
    fn open() -> Self {
        let profile = TemporaryProfile::new();
        let environment = file_environment(&profile.0);
        let app = boot(&profile.0, &environment);
        Self {
            app,
            profile,
            id: 1,
        }
    }

    /// Returns one simulated source filesystem, isolated even when source paths match.
    fn filesystem(&self, host: &str) -> PathBuf {
        self.profile.0.join(host).join("filesystem")
    }

    /// Resolves the physical test directory behind the source's logical checkout.
    fn checkout(&self, host: &str) -> PathBuf {
        self.filesystem(host)
            .join(PROJECT_PATH.trim_start_matches('/'))
    }

    /// Imports a project through the selected source and retains its persisted worktree context.
    fn workspace(&mut self, source: &Value) -> Value {
        self.id += 1;
        let project = open_project(
            &mut self.app,
            self.id,
            source["id"].as_str().unwrap(),
            PROJECT_PATH,
        );
        let workspaces =
            self.request(json!({"type":"projectWorkspaces.list","projectId":project["id"]}));
        json!({"sourceId":source["id"],"projectId":project["id"],"workspaceId":workspaces[0]["id"],
            "workspacePath":PROJECT_PATH})
    }

    /// Addresses a relative entry through the already selected project and source.
    fn target(context: &Value, path: &str) -> Value {
        let mut target = context.clone();
        target["path"] = json!(path);
        target
    }

    /// Sends the renderer DTO through the normal application request entry point.
    fn request(&mut self, request: Value) -> Value {
        self.id += 1;
        checked(&mut self.app, self.id, request)
    }
}
