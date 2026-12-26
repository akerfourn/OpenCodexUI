use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use opencodex_files::{PROTOCOL_VERSION, SourceReply, paths::native_path};
use serde_json::{Value, json};

static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(0);

#[test]
fn test_source_process_should_share_revision_checks_between_independent_clients() {
    let fixture = Fixture::new();
    let file = fixture.workspace.join("notes.txt");
    fs::write(&file, "\u{feff}before\r\n").unwrap();
    let mut request = fixture.request("workspaceFiles.read", "notes.txt");
    let saved = receive(fixture.start(&request, &json!([]))).result.unwrap();
    assert_eq!(saved["bom"], true);
    assert_eq!(saved["eol"], "crlf");

    request["type"] = json!("workspaceFiles.save");
    request["revision"] = saved["revision"].clone();
    request["bom"] = json!(true);
    request["content"] = json!("first\n");
    let first = fixture.start(&request, &json!([]));
    request["content"] = json!("second\n");
    let second = fixture.start(&request, &json!([]));
    let results = [receive(first).result, receive(second).result];
    let winners: Vec<_> = results
        .iter()
        .filter_map(|result| result.as_ref().ok())
        .collect();
    let conflicts: Vec<_> = results
        .iter()
        .filter_map(|result| result.as_ref().err())
        .collect();
    assert_eq!((winners.len(), conflicts.len()), (1, 1));
    assert_eq!(conflicts[0].code, "conflict");
    let text = winners[0]["content"].as_str().unwrap();
    assert!(matches!(text, "first\r\n" | "second\r\n"));
    assert_eq!(fs::read_to_string(file).unwrap(), format!("\u{feff}{text}"));
}

#[cfg(unix)]
#[test]
fn test_source_process_should_keep_link_authority_and_rename_the_link_itself() {
    let fixture = Fixture::new();
    let outside = fixture.workspace.with_file_name("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("entry.txt"), "external").unwrap();
    std::os::unix::fs::symlink(&outside, fixture.workspace.join("alias")).unwrap();
    let inspect = fixture.request("workspaceFiles.linkAccess", "alias");
    let link = receive(fixture.start(&inspect, &json!([]))).result.unwrap();
    assert_eq!(link["access"], "denied");
    let request = fixture.request("workspaceFiles.read", "alias/entry.txt");
    assert_eq!(
        receive(fixture.start(&request, &json!([])))
            .result
            .unwrap_err()
            .code,
        "accessDenied"
    );
    let grant = json!([{"destination":link["destination"],"access":"readOnly"}]);
    let opened = receive(fixture.start(&request, &grant)).result.unwrap();
    assert_eq!(opened["readOnly"], true);
    assert_eq!(opened["content"], "external");
    let mut rename = fixture.request("workspaceFiles.rename", "alias");
    rename["name"] = json!("new alias");
    let changed = receive(fixture.start(&rename, &json!([]))).result.unwrap();
    assert_eq!(changed["path"], "new alias");
    assert!(!fixture.workspace.join("alias").exists());
    assert_eq!(
        fs::read_link(fixture.workspace.join("new alias")).unwrap(),
        outside
    );
}

#[test]
fn test_source_process_should_reject_an_incompatible_frame_before_a_write() {
    let fixture = Fixture::new();
    let file = fixture.workspace.join("keep.txt");
    fs::write(&file, "keep").unwrap();
    let input = json!({
        "version":0,
        "request":fixture.request("workspaceFiles.delete", "keep.txt"),
        "grants":[]
    });
    let reply = receive(start(&fixture.program, &input));
    assert_eq!(reply.result.unwrap_err().code, "unsupported");
    assert_eq!(fs::read_to_string(file).unwrap(), "keep");
}

#[test]
fn test_source_process_should_resolve_only_html_in_the_requested_thread() {
    let fixture = Fixture::new();
    let thread_id = "018cc251-f400-7000-8000-000000000001";
    let directory = fixture
        .temporary
        .join("visualizations/2024/01/01")
        .join(thread_id);
    fs::create_dir_all(&directory).unwrap();
    let file = directory.join("chart.html");
    fs::write(&file, "<p>Chart</p>").unwrap();
    let mut request = json!({
        "type":"chatVisualizations.resolve",
        "codexHome":fixture.temporary, "threadId":thread_id, "date":"2024/01/01",
        "path":"chart.html", "includeContent":true
    });

    let preview = receive(fixture.start(&request, &json!([]))).result.unwrap();
    assert_eq!(
        preview,
        json!({"path":native_path(&file).unwrap(),"content":"<p>Chart</p>"})
    );
    request["path"] = json!(file);
    request["includeContent"] = json!(false);
    let link = receive(fixture.start(&request, &json!([]))).result.unwrap();
    assert_eq!(link, json!({"path":preview["path"]}));

    request["path"] = json!("../chart.html");
    let error = receive(fixture.start(&request, &json!([])))
        .result
        .unwrap_err();
    assert_eq!(error.code, "invalidPath");
}

#[test]
fn test_primary_directory_should_preserve_identity_and_refuse_a_taken_destination() {
    let fixture = Fixture::new();
    fs::write(fixture.workspace.join("notes.txt"), "preserve the checkout").unwrap();
    let request = json!({"type":"primaryDirectory","operation":"inspect","path":fixture.workspace});
    let before = receive(fixture.start(&request, &json!([]))).result.unwrap();
    let destination = fixture.temporary.join("moved checkout");
    fs::create_dir(&destination).unwrap();
    fs::write(destination.join("keep.txt"), "another directory").unwrap();
    let mut rename = json!({"type":"primaryDirectory","operation":"rename","path":fixture.workspace,
        "destinationPath":destination,"identity":before["identity"]});
    assert!(receive(fixture.start(&rename, &json!([]))).result.is_err());
    assert_eq!(
        fs::read_to_string(destination.join("keep.txt")).unwrap(),
        "another directory"
    );
    assert!(fixture.workspace.join("notes.txt").is_file());

    let destination = fixture.temporary.join("unused checkout");
    rename["destinationPath"] = json!(destination);
    rename["identity"] = json!("1:1:0");
    let error = receive(fixture.start(&rename, &json!([])))
        .result
        .unwrap_err();
    assert_eq!(error.code, "conflict");
    assert!(!destination.exists());
    rename["identity"] = before["identity"].clone();
    assert_eq!(
        receive(fixture.start(&rename, &json!([]))).result.unwrap(),
        Value::Null
    );
    assert!(!fixture.workspace.exists());
    assert_eq!(
        fs::read_to_string(destination.join("notes.txt")).unwrap(),
        "preserve the checkout"
    );
    let after = json!({"type":"primaryDirectory","operation":"inspect","path":destination});
    assert_eq!(
        receive(fixture.start(&after, &json!([]))).result.unwrap(),
        before
    );
}

struct Fixture {
    temporary: PathBuf,
    program: PathBuf,
    workspace: PathBuf,
}

impl Fixture {
    /// Places the compiled binary and its writer lock in a private test directory.
    fn new() -> Self {
        let temporary_root = PathBuf::from(
            native_path(&std::env::temp_dir()).expect("resolve the fixture's temporary root"),
        );
        let temporary = loop {
            let index = NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed);
            let directory = temporary_root.join(format!(
                "opencodex-files-test-{}-{index}",
                std::process::id()
            ));
            match fs::create_dir(&directory) {
                Ok(()) => break directory,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => panic!("Unable to create fixture: {error}"),
            }
        };
        let program = temporary.join(format!("opencodex-files{}", std::env::consts::EXE_SUFFIX));
        fs::copy(env!("CARGO_BIN_EXE_opencodex-files"), &program).unwrap();
        let workspace = temporary.join("test checkout");
        fs::create_dir(&workspace).unwrap();
        Self {
            temporary,
            program,
            workspace,
        }
    }

    /// Creates a source-native target using the desktop's request shape.
    fn request(&self, method: &str, path: &str) -> Value {
        json!({"type":method,"target":{"workspacePath":self.workspace,"path":path}})
    }

    /// Starts a complete private source request so another client can run concurrently.
    fn start(&self, request: &Value, grants: &Value) -> Child {
        start(
            &self.program,
            &json!({"version":PROTOCOL_VERSION,"request":request,"grants":grants}),
        )
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.temporary);
    }
}

/// Writes one frame and closes the input as Codex does for a supervised source process.
fn start(program: &Path, frame: &Value) -> Child {
    let mut child = Command::new(program)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(&serde_json::to_vec(frame).unwrap())
        .unwrap();
    child
}

/// Reads the real versioned reply and verifies normal helper exit.
fn receive(child: Child) -> SourceReply {
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let reply: SourceReply = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(reply.version, PROTOCOL_VERSION);
    reply
}
