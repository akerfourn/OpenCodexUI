use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use rusqlite::{Connection, TransactionBehavior};
use serde_json::{Value, json};

const TEST_TIMEOUT: Duration = Duration::from_secs(7);
static NEXT_PROFILE: AtomicU64 = AtomicU64::new(0);

#[test]
fn test_application_should_store_preferences_through_rust_in_an_existing_profile() {
    let profile = TemporaryProfile::new();
    let settings = profile.0.join("settings.json");
    fs::write(
        &settings,
        br#"{"language":"fr","onboardingCompleted":true}"#,
    )
    .unwrap();
    let mut app = Application::start(&profile.0);
    assert_eq!(
        app.receive()["result"],
        json!({ "language": "fr", "onboardingCompleted": true })
    );

    app.request(2, json!({ "type": "settings.update", "patch": { "language": "en", "onboardingCompleted": true } }));
    assert_eq!(app.receive()["result"], json!({ "saved": true }));
    let saved: Value = serde_json::from_slice(&fs::read(settings).unwrap()).unwrap();
    assert_eq!(
        saved,
        json!({ "language": "en", "onboardingCompleted": true })
    );

    app.request(
        3,
        json!({ "type": "emojiCatalog.update", "overrides": {
        "schemaVersion": 1, "overrides": { "🦀": { "addedAliases": [" rust ", "rust"] } }
    } }),
    );
    let normalized = json!({ "schemaVersion": 1, "overrides": {
        "🦀": { "addedAliases": ["rust"], "removedDefaultAliases": [] }
    } });
    assert_eq!(app.receive()["result"], normalized);
    app.request(4, json!({ "type": "emojiCatalog.get" }));
    assert_eq!(app.receive()["result"], normalized);
    app.request(5, json!({ "type": "settings.get" }));
    assert_eq!(app.receive()["result"], saved);
    app.request(
        6,
        json!({ "type": "projectTasks.list", "projectId": "project" }),
    );
    assert_eq!(app.receive()["result"], json!([]));
    app.request(
        7,
        json!({ "type": "projectTasks.delete", "taskId": "task" }),
    );
    assert_eq!(
        app.receive()["notice"]["event"]["requestType"],
        "projectTasks.delete"
    );
    assert_eq!(
        app.receive()["message"],
        "Project tasks require the local cache."
    );
    app.expect_clean_shutdown();
    assert!(!profile.0.join("opencodex-cache").exists());
}

#[test]
fn test_application_should_manage_tasks_in_the_existing_sqlite_schema() {
    let profile = TemporaryProfile::new();
    let database = create_existing_tasks(&profile.0);
    let mut app = Application::start(&profile.0);
    assert_eq!(app.receive()["ok"], true);

    app.request(2, json!({ "type": "projectTasks.create", "projectId": " project ",
        "title": "\u{feff} Finish Rust port ", "description": " details ", "status": "inProgress"
    }));
    let created = app.receive()["result"].clone();
    let task_id = created["id"].as_str().unwrap();
    assert_eq!(created["projectId"], "project");
    assert_eq!(created["title"], "Finish Rust port");
    assert_eq!(created["description"], "details");
    assert_eq!(created["createdAt"], created["updatedAt"]);
    assert_eq!(created["createdAt"].as_str().unwrap().len(), 24);

    app.request(
        3,
        json!({ "type": "projectTasks.list", "projectId": "project" }),
    );
    let tasks = app.receive()["result"].clone();
    assert_eq!(tasks[0], created);
    assert_eq!(tasks[1]["id"], "task");

    app.request(
        4,
        json!({ "type": "projectTasks.update", "taskId": task_id,
            "patch": { "description": "  ", "status": "toValidate" }
        }),
    );
    let updated = app.receive()["result"].clone();
    assert_eq!(updated["createdAt"], created["createdAt"]);
    assert_eq!(updated["description"], "");
    assert_eq!(updated["status"], "toValidate");

    app.request(
        5,
        json!({ "type": "projectTasks.create", "projectId": "missing",
            "title": "Orphan task", "description": "", "status": "todo"
        }),
    );
    assert_eq!(
        app.receive()["notice"]["event"]["requestType"],
        "projectTasks.create"
    );
    let denied = app.receive();
    assert_eq!(denied["ok"], false);
    assert!(denied["message"].as_str().unwrap().contains("FOREIGN KEY"));

    app.request(
        6,
        json!({ "type": "projectTasks.delete", "taskId": task_id }),
    );
    assert_eq!(app.receive()["result"], json!({ "ok": true }));
    let count: i64 = database
        .query_row("SELECT COUNT(*) FROM project_tasks", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 1);
    app.expect_clean_shutdown();
}

#[test]
fn test_application_should_preserve_a_concurrent_task_edit_without_blocking_the_protocol() {
    let profile = TemporaryProfile::new();
    let mut database = create_existing_tasks(&profile.0);
    let mut app = Application::start(&profile.0);
    assert_eq!(app.receive()["ok"], true);

    let legacy_write = database
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .unwrap();
    legacy_write
        .execute(
            "UPDATE project_tasks SET description = ?1 WHERE id = 'task'",
            ["Saved in the other instance"],
        )
        .unwrap();
    app.request(
        2,
        json!({ "type": "projectTasks.update", "taskId": "task",
            "patch": { "title": "Saved in the daemon", "description": null }
        }),
    );
    app.request(3, json!({ "type": "settings.get" }));
    let settings_reply = app.receive();
    assert_eq!(
        settings_reply["id"], 3,
        "settings should answer while SQLite is locked"
    );
    assert_eq!(settings_reply["ok"], true);
    legacy_write.commit().unwrap();

    let updated = app.receive();
    assert_eq!(updated["id"], 2);
    assert_eq!(updated["result"]["title"], "Saved in the daemon");
    assert_eq!(
        updated["result"]["description"],
        "Saved in the other instance"
    );
    app.expect_clean_shutdown();
}

/// Seeds the project relationship and task columns used by existing profiles.
fn create_existing_tasks(profile: &Path) -> Connection {
    let directory = profile.join("opencodex-cache");
    fs::create_dir(&directory).unwrap();
    let database = Connection::open(directory.join("opencodex-cache.sqlite")).unwrap();
    database
        .execute_batch(
            "PRAGMA journal_mode = WAL;
         PRAGMA foreign_keys = ON;
         CREATE TABLE projects (id TEXT PRIMARY KEY);
         CREATE TABLE project_tasks (
             id TEXT PRIMARY KEY,
             project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
             title TEXT NOT NULL,
             description TEXT NOT NULL DEFAULT '',
             status TEXT NOT NULL DEFAULT 'todo',
             created_at TEXT NOT NULL,
             updated_at TEXT NOT NULL
         );
         INSERT INTO projects (id) VALUES ('project');
         INSERT INTO project_tasks VALUES
             ('task', 'project', 'Existing task', '', 'todo',
              '2026-11-01T00:00:00.000Z', '2026-11-01T00:00:00.000Z');",
        )
        .unwrap();
    database
}

#[test]
fn test_application_should_forward_native_callbacks_and_events_with_overlapping_ids() {
    let profile = TemporaryProfile::new();
    let mut app = Application::start(&profile.0);
    assert!(app.receive()["ok"].as_bool().unwrap());

    app.request(
        2,
        json!({ "type": "projects.pickDirectory", "mode": "open" }),
    );
    assert_eq!(
        app.receive()["notice"]["event"]["type"],
        "connection.status"
    );
    let callback = app.receive();
    assert_eq!(callback["method"], "host.request");
    assert_eq!(callback["id"], 2);

    app.request(3, json!({ "type": "attachments.pickImages" }));
    let files = app.receive();
    assert_eq!(files["method"], "host.request");
    assert_eq!(files["params"]["type"], "pickAttachmentFiles");
    assert_ne!(files["id"], callback["id"]);
    let image = json!({ "kind": "image", "path": "fixture.png" });
    app.send(json!({ "kind": "response", "id": files["id"], "ok": true,
        "result": [image, { "kind": "file", "path": "fixture.txt" }]
    }));
    assert_eq!(
        app.receive(),
        json!({ "kind": "response", "id": 3, "ok": true, "result": [image] })
    );

    app.send(json!({ "kind": "response", "id": 2, "ok": true, "result": null }));
    assert_eq!(
        app.receive(),
        json!({ "kind": "response", "id": 2, "ok": true, "result": null })
    );
    app.expect_clean_shutdown();
}

/// Exercises the real daemon binary with a synthetic application worker.
struct Application {
    child: Child,
    input: Option<ChildStdin>,
    output: Receiver<Value>,
}

impl Application {
    /// Opens a private application connection pointed at temporary test data.
    fn start(directory: &Path) -> Self {
        let worker = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures/application/backend-worker.mjs");
        let mut child = Command::new(env!("CARGO_BIN_EXE_opencodex-daemon"))
            .args(["--app-stdio", "node"])
            .arg(worker)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("start the app daemon with the test worker");
        let input = child.stdin.take();
        let stdout = child.stdout.take().unwrap();
        let (sender, output) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let frame = serde_json::from_str(&line.unwrap()).unwrap();
                if sender.send(frame).is_err() {
                    break;
                }
            }
        });
        let mut app = Self {
            child,
            input,
            output,
        };
        app.send(json!({ "kind": "request", "id": 1, "method": "open",
            "params": { "protocolVersion": 1, "userDataPath": directory }
        }));
        app
    }

    /// Sends the same request payload used by the desktop.
    fn request(&mut self, id: u64, request: Value) {
        self.send(json!({ "kind": "request", "id": id, "method": "request", "params": request }));
    }

    /// Writes one complete application frame.
    fn send(&mut self, frame: Value) {
        let input = self.input.as_mut().unwrap();
        writeln!(input, "{frame}").unwrap();
        input.flush().unwrap();
    }

    /// Bounds a wait so a broken pipe fails the test instead of hanging Cargo.
    fn receive(&self) -> Value {
        self.output
            .recv_timeout(TEST_TIMEOUT)
            .expect("receive an application frame")
    }

    /// Closes input and verifies the daemon reaps its worker before returning.
    fn expect_clean_shutdown(&mut self) {
        self.input.take();
        let deadline = Instant::now() + TEST_TIMEOUT;
        while Instant::now() < deadline {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(status.success(), "application daemon exited with {status}");
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        panic!("application daemon did not exit after EOF");
    }
}

impl Drop for Application {
    fn drop(&mut self) {
        self.input.take();
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// Owns a test profile under the operating system's temporary directory.
struct TemporaryProfile(PathBuf);

impl TemporaryProfile {
    /// Reserves an empty path even after an interrupted test left data behind.
    fn new() -> Self {
        loop {
            let index = NEXT_PROFILE.fetch_add(1, Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("opencodex-app-{}-{index}", std::process::id()));
            match fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("could not create application test profile: {error}"),
            }
        }
    }
}

impl Drop for TemporaryProfile {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
