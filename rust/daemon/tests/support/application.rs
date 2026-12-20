use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use opencodex_files::paths::native_path;
use serde_json::{Value, json};

const TEST_TIMEOUT: Duration = Duration::from_secs(7);
static NEXT_PROFILE: AtomicU64 = AtomicU64::new(0);

/// Exercises the real application binary using its local stdin and stdout protocol.
pub struct Application {
    child: Child,
    input: Option<ChildStdin>,
    output: Receiver<Value>,
    response_timeout: Duration,
}

impl Application {
    /// Starts the binary with the specified compatibility arguments, or in native-only mode.
    pub fn spawn(directory: &Path, args: &[&OsStr]) -> Self {
        Self::spawn_with_startup(directory, args, false)
    }

    /// Also exercises the desktop's native startup events when requested.
    pub fn spawn_with_startup(directory: &Path, args: &[&OsStr], native_startup: bool) -> Self {
        Self::spawn_with_env(directory, args, native_startup, &[])
    }

    /// Runs an application with isolated launcher paths and fixture data for this process only.
    pub fn spawn_with_env(
        directory: &Path,
        args: &[&OsStr],
        native_startup: bool,
        env: &[(OsString, OsString)],
    ) -> Self {
        Self::spawn_with_options(directory, args, native_startup, env, json!({}))
    }

    /// Supplies packaged resources and other explicit application handshake options.
    pub fn spawn_with_options(
        directory: &Path,
        args: &[&OsStr],
        native_startup: bool,
        env: &[(OsString, OsString)],
        mut options: Value,
    ) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_opencodex-daemon"))
            .arg("--app-stdio")
            .args(args)
            .envs(env.iter().map(|(key, value)| (key, value)))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("start the application daemon");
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
            response_timeout: TEST_TIMEOUT,
        };
        options["protocolVersion"] = json!(1);
        options["userDataPath"] = json!(directory);
        options["nativeStartup"] = json!(native_startup);
        app.call(1, "open", options);
        app
    }

    /// Bounds fixtures that run several real source processes before replying.
    #[cfg(windows)]
    #[allow(dead_code)]
    pub fn with_response_timeout(mut self, timeout: Duration) -> Self {
        self.response_timeout = timeout;
        self
    }

    /// Sends the same request payload used by the desktop.
    pub fn request(&mut self, id: u64, request: Value) {
        self.call(id, "request", request);
    }

    /// Calls a private application method directly.
    pub fn call(&mut self, id: u64, method: &str, params: Value) {
        self.send(json!({ "kind": "request", "id": id, "method": method, "params": params }));
    }

    /// Writes one complete application frame.
    pub fn send(&mut self, frame: Value) {
        let input = self.input.as_mut().unwrap();
        writeln!(input, "{frame}").unwrap();
        input.flush().unwrap();
    }

    /// Bounds a wait so a broken pipe fails the test instead of hanging Cargo.
    pub fn receive(&self) -> Value {
        self.output
            .recv_timeout(self.response_timeout)
            .expect("receive an application frame")
    }

    /// Closes input and verifies the daemon reaps its worker before returning.
    pub fn expect_clean_shutdown(&mut self) {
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
pub struct TemporaryProfile(pub PathBuf);

impl TemporaryProfile {
    /// Reserves an empty path even after an interrupted test left data behind.
    pub fn new() -> Self {
        let temporary_root = PathBuf::from(
            native_path(&std::env::temp_dir()).expect("resolve the profile's temporary root"),
        );
        loop {
            let index = NEXT_PROFILE.fetch_add(1, Ordering::Relaxed);
            let path = temporary_root.join(format!("opencodex-app-{}-{index}", std::process::id()));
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
