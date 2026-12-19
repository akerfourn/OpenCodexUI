use std::fs;
use std::path::Path;

use serde_json::{Value, json};

#[path = "support/application.rs"]
mod application;
#[allow(dead_code)]
#[path = "support/native_chat.rs"]
mod native_chat;

use application::{Application, TemporaryProfile};
use native_chat::{prepare_profile, until_reply};

#[test]
fn test_custom_local_source_should_keep_its_checkout_and_persist_cli_diagnostics() {
    let profile = TemporaryProfile::new();
    prepare_profile(&profile.0);
    let path = profile.0.join("custom checkout");
    fs::create_dir(&path).unwrap();
    fs::write(
        Path::new(&path).join("hello.txt"),
        "From the selected source.\n",
    )
    .unwrap();
    let command = launcher(&profile);
    fs::write(
        profile.0.join("docker-containers.json"),
        json!({"codexVersion":"0.147.0"}).to_string(),
    )
    .unwrap();

    let mut app = boot(&profile);
    let created = checked(
        &mut app,
        2,
        json!({"type":"sources.create","kind":"custom","name":"Custom local",
        "settings":{"command":command,"hasLocalAccess":true,"openFolderCommand":"code %D"}}),
    );
    let source = &created["id"];
    assert_eq!(created["settings"]["openFolderCommand"], "code %D");
    assert_eq!(created["codex"]["version"], "0.147.0");
    assert_eq!(created["codex"]["status"], "outdated");
    let project = checked(
        &mut app,
        3,
        json!({"type":"projects.open","sourceId":source,"projectPath":path}),
    );
    assert_eq!(project["sourceId"], *source);
    let project_id = &project["id"];
    let workspace = checked(
        &mut app,
        4,
        json!({"type":"projectWorkspaces.list","projectId":project_id}),
    );
    let file = checked(
        &mut app,
        5,
        json!({"type":"workspaceFiles.read","target":{
        "workspaceId":workspace[0]["id"],"projectId":project_id,"sourceId":source,"workspacePath":path,
        "path":"hello.txt"}}),
    );
    assert_eq!(
        file["value"]["content"], "From the selected source.\n",
        "{file}"
    );
    let thread = checked(
        &mut app,
        6,
        json!({"type":"threads.create","sourceId":source,"projectPath":path}),
    );
    assert_eq!(thread["thread"]["sourceId"], *source);

    fs::write(
        profile.0.join("docker-containers.json"),
        json!({"codexVersion":"0.148.0"}).to_string(),
    )
    .unwrap();
    let edited = checked(
        &mut app,
        7,
        json!({"type":"sources.update","sourceId":source,
        "patch":{"name":"Renamed custom source","settings":{"color":"orange"}}}),
    );
    assert_eq!(edited["associatedProjectCount"], 1);
    assert_eq!(edited["codex"]["status"], "ready");
    assert_eq!(edited["codex"]["version"], "0.148.0");
    assert_eq!(edited["settings"]["command"], command);
    app.expect_clean_shutdown();

    let mut reopened = boot(&profile);
    let cached = checked(&mut reopened, 2, json!({"type":"sources.list"}));
    let custom = cached
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == *source)
        .unwrap();
    assert_eq!(custom["associatedProjectCount"], 1);
    assert_eq!(custom["codex"]["version"], "0.148.0");
    checked(
        &mut reopened,
        3,
        json!({"type":"sources.delete","sourceId":source}),
    );
    let persisted = checked(&mut reopened, 4, json!({"type":"projects.list"}));
    assert!(
        persisted
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["id"] == *project_id && row["sourceId"].is_null())
    );
    reopened.expect_clean_shutdown();
}

#[test]
fn test_local_resource_policy_should_validate_limits_and_restart_without_detaching_a_project() {
    let profile = TemporaryProfile::new();
    let (source, _) = prepare_profile(&profile.0);
    fs::write(
        profile.0.join("docker-containers.json"),
        json!({"recordSourcePid":true}).to_string(),
    )
    .unwrap();
    let mut app = boot(&profile);
    let request = json!({"type":"sources.resources.read","sourceId":source});
    let initial = checked(&mut app, 2, request.clone());
    assert_eq!(
        initial["settings"],
        json!({"priority":"normal","cpuLimitPercent":null})
    );
    let change = |resources: Value| json!({"type":"sources.update","sourceId":source,"patch":{"settings":{"resources":resources}}});
    let refused = send(
        &mut app,
        3,
        change(json!({"priority":"idle","cpuLimitPercent":0})),
    );
    assert_eq!(refused["ok"], false, "{refused}");
    assert!(refused.to_string().contains("between 1 and 100"));
    assert!(
        !profile.0.join("codex-fixture-pid.txt").exists(),
        "resource probing must leave the app-server stopped"
    );

    checked(
        &mut app,
        4,
        json!({"type":"sourceInstances.start","sourceId":source}),
    );
    let original_pid = fixture_pid(&profile);
    let cpu_limit = if initial["capabilities"]["cpuLimit"] == true {
        json!(20)
    } else {
        Value::Null
    };
    if initial["capabilities"]["priority"] == true {
        let policy = json!({"priority":"idle","cpuLimitPercent":cpu_limit});
        let saved = checked(&mut app, 5, change(policy.clone()));
        assert_eq!(saved["settings"]["resources"], policy);
        assert_eq!(saved["associatedProjectCount"], 1);
        assert_eq!(saved["codex"]["status"], "ready");
        let limited_pid = fixture_pid(&profile);
        assert_ne!(limited_pid, original_pid);
        #[cfg(windows)]
        assert_win32_idle_job(limited_pid);
        assert_eq!(checked(&mut app, 6, request.clone())["settings"], policy);
    }
    let restored = checked(&mut app, 7, change(initial["settings"].clone()));
    assert_eq!(restored["associatedProjectCount"], 1);
    assert_eq!(
        checked(&mut app, 8, request)["settings"],
        initial["settings"]
    );
    app.expect_clean_shutdown();
}

/// Reads the absolute mock source command used for both CLI modes in a test profile.
fn launcher(profile: &TemporaryProfile) -> String {
    let contents = fs::read(profile.0.join("settings.json")).unwrap();
    let settings: Value = serde_json::from_slice(&contents).unwrap();
    settings["codexCommand"].as_str().unwrap().into()
}

/// Starts the desktop protocol without launching the default source.
fn boot(profile: &TemporaryProfile) -> Application {
    let app = Application::spawn_with_startup(&profile.0, &[], true);
    let opened = app.receive();
    assert_eq!(opened["ok"], true, "{opened}");
    app
}

/// Receives the correlated native response, allowing normal source events to interleave.
fn send(app: &mut Application, id: u64, request: Value) -> Value {
    app.request(id, request);
    until_reply(app, id).0
}

/// Extracts the successful desktop result for one request.
fn checked(app: &mut Application, id: u64, request: Value) -> Value {
    let reply = send(app, id, request);
    assert_eq!(reply["ok"], true, "{reply}");
    reply["result"].clone()
}

/// Reads the process ID written by the Codex fixture itself during initialization.
fn fixture_pid(profile: &TemporaryProfile) -> u32 {
    fs::read_to_string(profile.0.join("codex-fixture-pid.txt"))
        .unwrap()
        .parse()
        .unwrap()
}

/// Verifies inherited Job Object ownership and the effective priority of the actual Codex child.
#[cfg(windows)]
fn assert_win32_idle_job(pid: u32) {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::ptr;
    use windows_sys::Win32::System::JobObjects::IsProcessInJob;
    use windows_sys::Win32::System::Threading::{
        GetPriorityClass, IDLE_PRIORITY_CLASS, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    // SAFETY: The fixture recorded its own PID and the requested handle permits inspection only.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    assert!(!handle.is_null());
    // SAFETY: OpenProcess returned a new owned handle.
    let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
    let mut in_job = 0;
    // SAFETY: The owned handle and output pointer are valid for these calls.
    unsafe {
        assert_ne!(
            IsProcessInJob(handle.as_raw_handle(), ptr::null_mut(), &mut in_job),
            0
        );
        assert_ne!(in_job, 0, "Codex should belong to the relay's job");
        assert_eq!(
            GetPriorityClass(handle.as_raw_handle()),
            IDLE_PRIORITY_CLASS
        );
    }
}
