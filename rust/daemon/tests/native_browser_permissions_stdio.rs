use std::fs;

use serde_json::{Value, json};

#[path = "support/application.rs"]
mod application;
#[allow(dead_code)]
#[path = "support/native_chat.rs"]
mod native_chat;

use application::{Application, TemporaryProfile};
use native_chat::{prepare_profile, until_reply};

#[test]
fn test_browser_permissions_should_back_up_the_reviewed_file_and_preserve_unrelated_toml() {
    let profile = TemporaryProfile::new();
    let (source, _) = configure(&profile);
    let directory = profile.0.join("codex-home/browser");
    fs::create_dir_all(&directory).unwrap();
    let path = directory.join("config.toml");
    let original = concat!(
        "# user note\n",
        "downloads = { allowed = [\"old.example\"], retries = 9223372036854775807 }\n",
        "[origins]\nallowed = [\"example.test\", \"example.test\"]\ndenied = [\"example.test\", \"other.test\"]\n"
    );
    fs::write(&path, original).unwrap();
    let mut first = start(&profile);
    let mut second = start(&profile);
    let context = json!({"sourceId":source,"threadId":null});
    let read = json!({"type":"browserPermissions.read","context":context});
    let initial = ok(call(&mut first, 2, read.clone()));
    let concurrent = ok(call(&mut second, 2, read.clone()));
    assert_eq!(initial["file"]["revision"], concurrent["file"]["revision"]);
    assert_eq!(
        entries(&initial).len(),
        4,
        "duplicates in a single array are collapsed in the display"
    );
    let edit = json!({"type":"browserPermissions.change","context":context,"revision":initial["file"]["revision"],
        "change":{"resource":"origins","pattern":"example.test","decision":"denied"}});
    let changed = ok(call(&mut first, 3, edit.clone()));
    assert_ne!(changed["file"]["revision"], initial["file"]["revision"]);
    refused(call(&mut second, 3, edit), "BROWSER_CONFLICT");
    assert_eq!(
        fs::read_to_string(directory.join("config.toml.opencodexui.bak")).unwrap(),
        original
    );
    let actual = fs::read_to_string(&path).unwrap();
    assert!(actual.contains("# user note"));
    assert!(actual.contains("9223372036854775807"));
    assert_eq!(
        entries(&changed)
            .iter()
            .filter(|entry| entry["pattern"] == "example.test")
            .map(|entry| entry["decision"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["denied"]
    );

    let mut external = actual.clone();
    external.push_str("# edited outside OpenCodexUI\n");
    fs::write(&path, &external).unwrap();
    refused(
        call(
            &mut first,
            4,
            json!({"type":"browserPermissions.change","context":context,"revision":changed["file"]["revision"],
        "change":{"resource":"downloads","pattern":"old.example","decision":"reset"}}),
        ),
        "BROWSER_CONFLICT",
    );
    assert_eq!(fs::read_to_string(path).unwrap(), external);
    first.expect_clean_shutdown();
    second.expect_clean_shutdown();
}

#[test]
fn test_browser_permissions_should_write_only_the_owned_session_and_refuse_to_restart_a_busy_source()
 {
    let profile = TemporaryProfile::new();
    let (source, project) = configure(&profile);
    let mut app = start(&profile);
    let created = ok(call(
        &mut app,
        2,
        json!({"type":"threads.create","sourceId":source,
        "projectPath":project,"workspaceId":"workspace"}),
    ));
    let id = created["thread"]["id"].as_str().unwrap();
    let context = json!({"sourceId":source,"threadId":id});
    let browser = profile.0.join("codex-home/browser");
    fs::create_dir_all(&browser).unwrap();
    let global_path = browser.join("config.toml");
    let global = "[origins]\ndeny_hint = 5\ndenied = [\"private.example\"]\n";
    fs::write(&global_path, global).unwrap();

    let initial = ok(call(
        &mut app,
        3,
        json!({"type":"browserPermissions.read","context":context}),
    ));
    assert!(entries(&initial).is_empty());
    assert_eq!(
        initial["global"]["entries"][0]["pattern"],
        "private.example"
    );
    let edited = ok(call(
        &mut app,
        4,
        json!({"type":"browserPermissions.change","context":context,
        "revision":initial["file"]["revision"],"change":{"resource":"uploads","pattern":"fixture.example","decision":"denied"}}),
    ));
    assert_eq!(edited["file"]["entries"][0]["resource"], "uploads");
    assert!(
        browser
            .join("sessions")
            .join(format!("{id}.toml"))
            .is_file()
    );
    assert_eq!(fs::read_to_string(global_path).unwrap(), global);
    refused(
        call(
            &mut app,
            5,
            json!({"type":"browserPermissions.read","context":{"sourceId":source,"threadId":"../outside"}}),
        ),
        "BROWSER_INVALID",
    );

    app.request(6, json!({"type":"turn.start","threadId":id,"sourceId":source,"projectPath":project,"text":"Hold the fixture open."}));
    let approval = loop {
        let frame = app.receive();
        assert_ne!(frame["id"], 6, "{frame}");
        if frame["notice"]["event"]["type"] == "approval.requested" {
            break frame["notice"]["event"]["approval"]["id"].clone();
        }
    };
    let reload = json!({"type":"browserPermissions.reload","sourceId":source});
    refused(call(&mut app, 7, reload.clone()), "BROWSER_BUSY");
    app.request(
        8,
        json!({"type":"approval.respond","approvalId":approval,"decision":"decline"}),
    );
    wait_for_completion(&app);
    ok(call(&mut app, 9, reload));
    app.expect_clean_shutdown();
}

#[cfg(unix)]
#[test]
fn test_browser_permissions_should_reject_a_symbolic_leaf_and_replace_a_symbolic_backup() {
    use std::os::unix::fs::symlink;

    let profile = TemporaryProfile::new();
    let (source, _) = configure(&profile);
    let mut app = start(&profile);
    let browser = profile.0.join("codex-home/browser");
    fs::create_dir_all(&browser).unwrap();
    let original = browser.join("unrelated.toml");
    let config = browser.join("config.toml");
    let backup = browser.join("config.toml.opencodexui.bak");
    fs::write(&original, "[origins]\nallowed = ['private.example']\n").unwrap();
    symlink(&original, &config).unwrap();
    let context = json!({"sourceId":source,"threadId":null});
    let read = json!({"type":"browserPermissions.read","context":context});
    refused(call(&mut app, 2, read.clone()), "BROWSER_FORMAT");
    fs::remove_file(&config).unwrap();
    let before = "[uploads]\nallowed = ['fixture.example']\n";
    fs::write(&config, before).unwrap();
    symlink(&original, &backup).unwrap();
    let snapshot = ok(call(&mut app, 3, read));
    ok(call(
        &mut app,
        4,
        json!({"type":"browserPermissions.change","context":context,"revision":snapshot["file"]["revision"],
        "change":{"resource":"uploads","pattern":"fixture.example","decision":"reset"}}),
    ));
    assert_eq!(
        fs::read_to_string(original).unwrap(),
        "[origins]\nallowed = ['private.example']\n"
    );
    assert_eq!(fs::read_to_string(backup).unwrap(), before);
    app.expect_clean_shutdown();
}

/// Configures a source that reports its actual test-local browser directory.
fn configure(profile: &TemporaryProfile) -> (String, String) {
    let result = prepare_profile(&profile.0);
    fs::write(
        profile.0.join("docker-containers.json"),
        json!({"browserUserConfig":true}).to_string(),
    )
    .unwrap();
    result
}

/// Opens the daemon without a compatibility worker.
fn start(profile: &TemporaryProfile) -> Application {
    let app = Application::spawn(&profile.0, &[]);
    ok(app.receive());
    app
}

/// Sends a desktop request and returns its correlated reply.
fn call(app: &mut Application, id: u64, message: Value) -> Value {
    app.request(id, message);
    until_reply(app, id).0
}

/// Extracts the successful response body.
fn ok(frame: Value) -> Value {
    assert_eq!(frame["ok"], true, "{frame}");
    frame["result"].clone()
}

/// Verifies a stable browser error code.
fn refused(frame: Value, code: &str) {
    assert_eq!(frame["ok"], false, "{frame}");
    assert!(
        frame["message"]
            .as_str()
            .is_some_and(|message| message.starts_with(code)),
        "{frame}"
    );
}

/// Reads the resolved local rule rows without the inherited global view.
fn entries(snapshot: &Value) -> &[Value] {
    snapshot["file"]["entries"].as_array().unwrap()
}

/// Ensures an active test turn has completed and its durable reservation released before reload.
fn wait_for_completion(app: &Application) {
    let mut seen = [false; 3];
    while !seen.iter().all(|value| *value) {
        let frame = app.receive();
        if frame["id"] == 6 {
            ok(frame.clone());
            seen[0] = true;
        }
        if frame["id"] == 8 {
            ok(frame.clone());
            seen[1] = true;
        }
        if frame["notice"]["event"]["type"] == "turn.completed" {
            seen[2] = true;
        }
    }
}
