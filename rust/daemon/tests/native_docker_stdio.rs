use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use rusqlite::{Connection, params};
use serde_json::{Value, json};

#[path = "support/application.rs"]
mod application;
#[allow(dead_code)]
#[path = "support/native_chat.rs"]
mod native_chat;
use application::{Application, TemporaryProfile};
use native_chat::{prepare_profile, until_reply};

#[test]
fn test_docker_host_should_work_without_codex_and_bound_container_logs() {
    let profile = TemporaryProfile::new();
    let docker = compile_docker_fixture(&profile.0);
    let fixture = docker.parent().unwrap().to_path_buf();
    let path = std::env::join_paths(std::iter::once(fixture).chain(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    )))
    .unwrap();
    let mut app = Application::spawn_with_env(&profile.0, &[], false, &[("PATH".into(), path)]);
    assert_eq!(app.receive()["ok"], true);
    let host = checked(&mut app, 2, json!({"type":"docker.host.snapshot.read"}));
    assert_eq!(
        host["availability"],
        json!({
            "available":true,"clientVersion":"fixture","serverVersion":"fixture-server","serverApiVersion":"1.0"
        })
    );
    assert_eq!(host["containers"][0]["id"], "fixture-container");
    for (id, method) in [
        "docker.host.container.start",
        "docker.host.container.stop",
        "docker.host.container.restart",
    ]
    .into_iter()
    .enumerate()
    {
        checked(
            &mut app,
            id as u64 + 3,
            json!({"type":method,"containerId":"fixture-container"}),
        );
    }
    let output = checked(
        &mut app,
        6,
        json!({"type":"docker.host.container.logs.read",
        "containerId":"fixture-container","tail":10}),
    );
    let stdout = output["stdout"].as_str().unwrap();
    assert_eq!(stdout.encode_utf16().count(), 250_000);
    assert!(stdout.ends_with('🐈'));
    assert_eq!(output["stdoutTruncated"], true);
    assert_eq!(output["stderr"], "fixture error stream");
    app.expect_clean_shutdown();
}

#[test]
fn test_compose_should_require_a_file_and_scope_actions_to_the_selected_worktree() {
    let profile = TemporaryProfile::new();
    let (source, _) = prepare_profile(&profile.0);
    let path = profile.0.join("compose-worktree");
    fs::create_dir(&path).unwrap();
    fs::write(path.join("compose.yaml"), "services: {}\n").unwrap();
    fs::write(path.join("docker-compose.yml"), "services: {}\n").unwrap();
    let database =
        Connection::open(profile.0.join("opencodex-cache/opencodex-cache.sqlite")).unwrap();
    database
        .execute(
            "INSERT INTO project_workspaces(id,project_id,source_id,source_key,path,is_primary)
         VALUES('secondary','project',?1,?1,?2,0)",
            params![source, path.to_str()],
        )
        .unwrap();
    fs::write(
        profile.0.join("docker-containers.json"),
        r#"{"composeActions":true}"#,
    )
    .unwrap();
    let mut app = Application::spawn(&profile.0, &[]);
    let opened = app.receive();
    assert_eq!(opened["result"]["defaultSourceId"], source, "{opened}");
    let mut request = json!({"type":"docker.compose.service.up","sourceId":source,"projectPath":path,
        "workspaceId":"secondary","serviceName":"fixture-service"});
    app.request(2, request.clone());
    let (reply, _) = until_reply(&mut app, 2);
    assert_eq!(reply["ok"], false, "{reply}");
    assert!(
        reply.to_string().contains("Select a Compose file"),
        "{reply}"
    );
    request["composeFile"] = json!("compose.yaml");
    let mut invalid = request.clone();
    invalid["serviceName"] = json!("--help");
    app.request(3, invalid);
    assert_eq!(until_reply(&mut app, 3).0["ok"], false);
    let used = || {
        database
            .query_row(
                "SELECT compose_used FROM project_workspaces WHERE id='secondary'",
                [],
                |row| row.get::<_, bool>(0),
            )
            .unwrap()
    };
    assert!(
        !used(),
        "invalid requests must leave the Compose marker untouched"
    );

    for (id, method) in [
        "docker.compose.service.up",
        "docker.compose.service.stop",
        "docker.compose.service.restart",
    ]
    .into_iter()
    .enumerate()
    {
        request["type"] = json!(method);
        checked(&mut app, id as u64 + 4, request.clone());
    }
    assert!(
        used(),
        "workspace maintenance must know this stack has been used"
    );
    request["type"] = json!("docker.compose.service.logs.read");
    request["tail"] = json!(20);
    let logs = checked(&mut app, 7, request);
    assert_eq!(logs["serviceName"], "fixture-service");
    assert_eq!(logs["stdout"], "service output\n");
    assert_eq!(logs["stderr"], "service diagnostic\n");
    assert_eq!(logs["stdoutTruncated"], false);
    app.expect_clean_shutdown();
}

/// Builds a disposable host CLI stub before any host container lifecycle request is sent.
fn compile_docker_fixture(directory: &Path) -> PathBuf {
    let program = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/application/native-docker-host.rs");
    let output = directory.join(format!("docker{}", std::env::consts::EXE_SUFFIX));
    let result = Command::new("rustc")
        .args(["--edition=2024", "-o"])
        .arg(&output)
        .arg(program)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    output
}

/// Returns one confirmed protocol result.
fn checked(app: &mut Application, id: u64, request: Value) -> Value {
    app.request(id, request);
    let (reply, _) = until_reply(app, id);
    assert_eq!(reply["ok"], true, "{reply}");
    reply["result"].clone()
}
