use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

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
    app.expect_clean_shutdown();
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
