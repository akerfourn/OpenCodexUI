use std::fs;
use std::path::PathBuf;

use rusqlite::{Connection, params};
use serde_json::{Value, json};

#[path = "support/application.rs"]
mod application;
#[path = "support/fixture_files.rs"]
mod fixture_files;
#[path = "support/native_file_mutations.rs"]
mod mutations;
#[allow(dead_code)]
#[path = "support/native_chat.rs"]
mod native_chat;
#[path = "support/native_file_previews.rs"]
mod previews;

use application::{Application, TemporaryProfile};
use fixture_files::link_directory;
use native_chat::{git, prepare_profile, until_reply};

#[test]
fn test_native_files_should_preserve_utf8_bom_and_crlf_when_saving() {
    let mut fixture = Fixture::open();
    let path = "résumé.txt";
    let file = fixture.path.join(path);
    fs::write(&file, b"\xef\xbb\xbfFirst\r\nSecond\r\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&file, fs::Permissions::from_mode(0o754)).unwrap();
    }

    let target = fixture.target(path);
    let first = fixture.file("workspaceFiles.read", &target);
    let revision = &first["value"]["revision"];
    assert_eq!(first["value"]["bom"], true);
    assert_eq!(first["value"]["eol"], "crlf");
    assert_eq!(first["value"]["content"], "First\r\nSecond\r\n");
    assert_eq!(first["value"]["readOnly"], false);
    let saved = fixture.request(save(&target, revision, "Ça marche\nSeconde ligne\n", true));
    assert_eq!(saved["ok"], true, "{saved}");
    assert_ne!(saved["value"]["revision"], *revision);
    assert_eq!(saved["value"]["content"], "Ça marche\r\nSeconde ligne\r\n");
    assert_eq!(
        fs::read(&file).unwrap(),
        "\u{feff}Ça marche\r\nSeconde ligne\r\n".as_bytes()
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o754
        );
    }
    let checked = fixture.request(json!({
        "type":"workspaceFiles.check", "target":target, "revision":saved["value"]["revision"]
    }));
    assert_eq!(checked, json!({"ok":true, "value":true}));
    fixture.app.expect_clean_shutdown();
}

#[test]
fn test_native_files_should_preserve_a_newer_version_when_daemons_race_to_save() {
    let mut fixture = Fixture::open();
    let mut other = Application::spawn(&fixture.profile.0, &[]);
    let opened = other.receive();
    assert_eq!(opened["ok"], true, "{opened}");
    let path = "shared.txt";
    fs::write(fixture.path.join(path), "Original\n").unwrap();
    let target = fixture.target(path);
    let opened = fixture.file("workspaceFiles.read", &target);
    let revision = &opened["value"]["revision"];

    fixture
        .app
        .request(100, save(&target, revision, "First\n", false));
    other.request(101, save(&target, revision, "Other\n", false));
    let first = until_reply(&fixture.app, 100).0["result"].clone();
    let second = until_reply(&other, 101).0["result"].clone();
    let winner = if first["ok"] == true {
        assert_eq!(second["code"], "conflict", "{second}");
        "First\n"
    } else {
        assert_eq!(second["ok"], true, "{second}");
        assert_eq!(first["code"], "conflict", "{first}");
        "Other\n"
    };
    assert_eq!(fs::read_to_string(fixture.path.join(path)).unwrap(), winner);
    let checked = fixture.request(json!({
        "type":"workspaceFiles.check", "target":target, "revision":revision
    }));
    assert_eq!(checked, json!({"ok":true, "value":false}));
    assert_eq!(fs::read_dir(&fixture.path).unwrap().count(), 1);
    other.expect_clean_shutdown();
    fixture.app.expect_clean_shutdown();
}

#[test]
fn test_native_files_should_refuse_lossy_saves_or_recreation_after_deletion() {
    let mut fixture = Fixture::open();
    fs::write(fixture.path.join("mixed.txt"), b"one\ntwo\r\n").unwrap();
    fs::write(fixture.path.join("removed.txt"), b"Original\n").unwrap();
    fs::write(fixture.path.join("invalid.txt"), b"\xff\xfe").unwrap();
    fs::write(
        fixture.path.join("large.txt"),
        vec![b'x'; 2 * 1024 * 1024 + 1],
    )
    .unwrap();

    let mixed = fixture.target("mixed.txt");
    let mixed_file = fixture.file("workspaceFiles.read", &mixed);
    assert_eq!(mixed_file["value"]["readOnly"], true);
    assert_eq!(mixed_file["value"]["eol"], "mixed");
    assert_eq!(
        fixture.request(save(
            &mixed,
            &mixed_file["value"]["revision"],
            "replacement",
            false
        ))["code"],
        "readOnly"
    );
    let removed = fixture.target("removed.txt");
    let removed_file = fixture.file("workspaceFiles.read", &removed);
    fs::remove_file(fixture.path.join("removed.txt")).unwrap();
    assert_eq!(
        fixture.request(save(
            &removed,
            &removed_file["value"]["revision"],
            "replacement",
            false
        ))["code"],
        "inaccessible"
    );
    assert!(!fixture.path.join("removed.txt").exists());
    for (path, code) in [
        ("invalid.txt", "encoding"),
        ("large.txt", "tooLarge"),
        ("../other", "invalidPath"),
    ] {
        let target = fixture.target(path);
        assert_eq!(fixture.file("workspaceFiles.read", &target)["code"], code);
    }
    fixture.app.expect_clean_shutdown();
}

#[test]
fn test_native_files_should_list_and_preview_assets_with_the_existing_wire_types() {
    let mut fixture = Fixture::open();
    fs::create_dir(fixture.path.join("theme.d")).unwrap();
    fs::write(fixture.path.join(".notes"), b"hidden\n").unwrap();
    fs::write(fixture.path.join("image.png"), b"\x89PNG\r\n\x1a\n").unwrap();
    fs::write(fixture.path.join("layout.css"), b"html{}").unwrap();
    fs::write(fixture.path.join("notes.pdf"), b"%PDF-1.6\n").unwrap();
    fs::write(fixture.path.join("sound.wav"), b"RIFF\x04\x00\x00\x00WAVE").unwrap();
    let root = fixture.target("");
    let list = fixture.file("workspaceFiles.list", &root);
    assert_eq!(
        list,
        json!({"ok":true, "value":[
            {"name":"theme.d","kind":"directory"}, {"name":".notes","kind":"file"},
            {"name":"image.png","kind":"file"}, {"name":"layout.css","kind":"file"},
            {"name":"notes.pdf","kind":"file"}, {"name":"sound.wav","kind":"file"}
        ]})
    );
    assert_eq!(
        fixture.file("workspaceFiles.stat", &root)["value"]["kind"],
        "directory"
    );

    for (path, flag, kind) in [
        ("image.png", "previewImages", "image"),
        ("notes.pdf", "previewPdf", "pdf"),
        ("sound.wav", "previewAudio", "audio"),
    ] {
        let target = fixture.target(path);
        let mut request = json!({"type":"workspaceFiles.read", "target":target});
        request[flag] = json!(true);
        let preview = fixture.request(request);
        assert_eq!(preview["value"]["kind"], kind, "{preview}");
        assert_eq!(preview["value"]["readOnly"], true);
        assert_eq!(
            fixture.file("workspaceFiles.read", &target)["code"],
            "binary"
        );
    }
    let asset = fixture.target("layout.css");
    assert_eq!(
        fixture.file("workspaceFiles.previewAsset", &asset)["value"],
        json!({"byteLength":6, "dataBase64":"aHRtbHt9", "mimeType":"text/css; charset=utf-8"})
    );
    let generated = fixture.profile.0.join("generated.png");
    fs::copy(fixture.path.join("image.png"), &generated).unwrap();
    let artifact = fixture.request(json!({
        "type":"images.read", "sourceId":fixture.source, "projectPath":null, "path":generated
    }));
    assert_eq!(
        artifact["value"]["dataUrl"],
        "data:image/png;base64,iVBORw0KGgo="
    );
    fixture.app.expect_clean_shutdown();
}

#[test]
fn test_native_visualizations_should_resolve_paths_from_the_selected_codex_home() {
    let mut fixture = Fixture::open();
    let thread_id = "018cc251-f400-7000-8000-000000000001";
    let directory = fixture
        .profile
        .0
        .join("codex-home/visualizations/2024/01/01")
        .join(thread_id);
    fs::create_dir_all(&directory).unwrap();
    let path = directory.join("report.html");
    fs::write(&path, "<p>Chart</p>").unwrap();

    let result = fixture.request(json!({
        "type":"chatVisualizations.resolve", "sourceId":fixture.source, "threadId":thread_id,
        "date":"2024/01/01", "path":"report.html", "includeContent":false,
        "codexHome":fixture.path
    }));

    let expected = opencodex_files::paths::native_path(&path).unwrap();
    assert_eq!(result, json!({"ok":true,"value":{"path":expected}}));
    fixture.app.expect_clean_shutdown();
}

#[test]
fn test_native_files_should_persist_link_grants_for_one_worktree_and_preserve_them_on_settings_updates()
 {
    let mut fixture = Fixture::open();
    let secondary = fixture.profile.0.join("secondary");
    let outside = fixture.profile.0.join("external");
    fs::create_dir(&outside).unwrap();
    fs::create_dir(&secondary).unwrap();
    fs::write(outside.join("entry.txt"), "Shared\n").unwrap();
    link_directory(&fixture.path.join("shared"), &outside);
    link_directory(&secondary.join("shared"), &outside);
    fixture.database().execute(
        "INSERT INTO project_workspaces (id, project_id, source_id, source_key, path, is_primary)
         VALUES ('secondary', 'project', ?1, ?1, ?2, 0)",
        params![fixture.source, secondary.to_str()],
    ).unwrap();
    let target = fixture.target("shared/entry.txt");
    let root = fixture.target("");
    let listing = fixture.file("workspaceFiles.list", &root);
    assert_eq!(
        listing["value"][0]["linkError"], "accessDenied",
        "{listing}"
    );
    assert_eq!(
        fixture.file("workspaceFiles.read", &target)["code"],
        "accessDenied"
    );
    let link_target = fixture.target("shared");
    let inspected = fixture.file("workspaceFiles.linkAccess", &link_target);
    let destination = &inspected["value"]["destination"];
    assert_eq!(inspected["value"]["external"], true);
    assert_eq!(
        fixture.request(json!({
            "type":"workspaceFiles.setLinkAccess", "target":link_target,
            "destination":"different destination", "access":"readWrite"
        }))["code"],
        "conflict"
    );
    let mut grant = json!({"type":"workspaceFiles.setLinkAccess", "target":link_target,
        "destination":destination, "access":"readOnly"});
    let read_only = fixture.request(grant.clone());
    assert_eq!(read_only["value"]["access"], "readOnly");
    let file = fixture.file("workspaceFiles.read", &target);
    assert_eq!(file["value"]["readOnly"], true);
    assert_eq!(
        fixture.request(save(&target, &file["value"]["revision"], "Wrong", false))["code"],
        "readOnly"
    );

    let mut other_target = target.clone();
    other_target["workspaceId"] = json!("secondary");
    other_target["workspacePath"] = json!(secondary);
    assert_eq!(
        fixture.file("workspaceFiles.read", &other_target)["code"],
        "accessDenied"
    );
    grant["access"] = json!("readWrite");
    assert_eq!(fixture.request(grant.clone())["ok"], true);
    let settings =
        fixture.request(json!({"type":"settings.update","patch":{"fileOpeningMode":"external"}}));
    assert_eq!(settings["fileLinkGrants"][0]["destination"], *destination);
    assert_eq!(settings["fileLinkGrants"][0]["access"], "readWrite");
    let file = fixture.file("workspaceFiles.read", &target);
    let saved = fixture.request(save(
        &target,
        &file["value"]["revision"],
        "From editor\n",
        false,
    ));
    assert_eq!(saved["ok"], true, "{saved}");
    assert_eq!(
        fs::read_to_string(outside.join("entry.txt")).unwrap(),
        "From editor\n"
    );

    grant["access"] = json!("denied");
    assert_eq!(fixture.request(grant)["ok"], true);
    let settings = fixture.request(json!({"type":"settings.get"}));
    assert_eq!(settings["fileOpeningMode"], "external");
    assert_eq!(settings["fileLinkGrants"][0]["access"], "denied");
    assert_eq!(
        fixture.file("workspaceFiles.read", &target)["code"],
        "accessDenied"
    );
    fixture.app.expect_clean_shutdown();
}

#[test]
fn test_native_files_should_reject_writes_after_workspace_maintenance_is_reserved() {
    let mut fixture = Fixture::open();
    let target = fixture.target("notes.txt");
    fs::write(fixture.path.join("notes.txt"), "Initial\n").unwrap();
    let file = fixture.file("workspaceFiles.read", &target);
    let destination = fixture.profile.0.join("planned move");
    let git_directory = fixture.path.join(".git");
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
                git_directory.to_str()
            ],
        )
        .unwrap();
    let reply = fixture.request(save(&target, &file["value"]["revision"], "Wrong\n", false));
    assert_eq!(reply["code"], "unavailable", "{reply}");
    assert!(
        reply["details"]
            .as_str()
            .unwrap()
            .contains("pending maintenance")
    );
    assert_eq!(
        fs::read_to_string(fixture.path.join("notes.txt")).unwrap(),
        "Initial\n"
    );
    fixture.app.expect_clean_shutdown();
}

#[test]
fn test_native_files_should_check_git_ignore_using_literal_paths() {
    let mut fixture = Fixture::open();
    git(&fixture.path, &["init", "-q"]);
    fs::write(fixture.path.join(".gitignore"), "*.data\n").unwrap();
    fs::write(fixture.path.join("tracked.data"), "Tracked\n").unwrap();
    git(&fixture.path, &["add", "-f", "--", "tracked.data"]);
    let target = fixture.target("");
    let result = fixture.request(json!({
        "type":"workspaceFiles.ignored", "target":target,
        "paths":["-v.data", "résumé final.data", "tracked.data", "-v.data", "visible.txt"]
    }));
    assert_eq!(
        result,
        json!({"ok":true,"value":["-v.data","résumé final.data"]})
    );
    let invalid = fixture.request(json!({
        "type":"workspaceFiles.ignored", "target":target, "paths":["../out"]
    }));
    assert_eq!(invalid["code"], "invalidPath");
    fixture.app.expect_clean_shutdown();
}

/// Builds the request sent by the editor after opening a specific revision.
fn save(target: &Value, revision: &Value, content: &str, bom: bool) -> Value {
    json!({"type":"workspaceFiles.save","target":target,"revision":revision,"content":content,"bom":bom})
}

struct Fixture {
    app: Application,
    profile: TemporaryProfile,
    path: PathBuf,
    source: String,
    request_id: u64,
}

impl Fixture {
    /// Opens a native-only application with a persisted local project and worktree.
    fn open() -> Self {
        let profile = TemporaryProfile::new();
        let (source, path) = prepare_profile(&profile.0);
        let app = Application::spawn(&profile.0, &[]);
        let opened = app.receive();
        assert_eq!(opened["ok"], true, "{opened}");
        Self {
            app,
            profile,
            source,
            path: path.into(),
            request_id: 1,
        }
    }

    /// Returns the immutable editor identity of the selected workspace entry.
    fn target(&self, path: &str) -> Value {
        json!({"workspaceId":"workspace","projectId":"project",
            "sourceId":self.source,"workspacePath":self.path,"path":path})
    }

    /// Reads the actual typed response from the daemon application protocol.
    fn request(&mut self, request: Value) -> Value {
        self.request_id += 1;
        self.app.request(self.request_id, request);
        let (reply, _) = until_reply(&self.app, self.request_id);
        assert_eq!(reply["ok"], true, "{reply}");
        reply["result"].clone()
    }

    /// Requests an operation that needs only the target identity.
    fn file(&mut self, operation: &str, target: &Value) -> Value {
        self.request(json!({"type":operation,"target":target}))
    }

    /// Opens the fixture's database for creating persisted workspace scenarios.
    fn database(&self) -> Connection {
        Connection::open(
            self.profile
                .0
                .join("opencodex-cache/opencodex-cache.sqlite"),
        )
        .unwrap()
    }
}
