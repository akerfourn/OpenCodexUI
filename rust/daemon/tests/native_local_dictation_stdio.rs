#[path = "support/application.rs"]
#[allow(dead_code)]
mod application;

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use application::{Application, TemporaryProfile};
use serde_json::{Value, json};

// ONNX IR 8, opset 13. One float tensor is both the graph input and output.
const IDENTITY_MODEL: &[u8] = &[
    8, 8, 58, 52, 18, 8, 73, 100, 101, 110, 116, 105, 116, 121, 90, 19, 10, 5, 97, 117, 100, 105,
    111, 18, 10, 10, 8, 8, 1, 18, 4, 10, 2, 8, 1, 98, 19, 10, 5, 97, 117, 100, 105, 111, 18, 10,
    10, 8, 8, 1, 18, 4, 10, 2, 8, 1, 66, 2, 16, 13,
];

#[test]
fn test_worker_should_release_the_dynamic_onnx_environment_before_process_exit() {
    let Some(runtime) = desktop_runtime() else {
        // The native runtime is supplied by the desktop's npm dependencies.
        return;
    };
    let profile = TemporaryProfile::new();
    let weights = profile.0.join("onnx");
    fs::create_dir(&weights).unwrap();
    for file in [
        "config.json",
        "generation_config.json",
        "tokenizer.json",
        "tokenizer_config.json",
        "preprocessor_config.json",
    ] {
        fs::write(profile.0.join(file), "{}").unwrap();
    }
    for file in [
        "encoder_model_quantized.onnx",
        "decoder_model_merged_quantized.onnx",
    ] {
        fs::write(weights.join(file), IDENTITY_MODEL).unwrap();
    }

    let mut child = Command::new(env!("CARGO_BIN_EXE_opencodex-daemon"))
        .arg("--dictation-worker")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut owner = child.stdin.take().unwrap();
    let request = json!({"directory":profile.0,"library":runtime,
        "operation":{"Transcribe":{"audio":"AAA=","language":"en"}}});
    writeln!(owner, "{request}").unwrap();
    owner.flush().unwrap();

    let deadline = Instant::now() + Duration::from_secs(8);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("the dictation worker did not exit after releasing ONNX Runtime");
        }
        thread::sleep(Duration::from_millis(10));
    }
    let output = child.wait_with_output().unwrap();
    drop(owner);
    assert!(
        output.status.success(),
        "dictation worker exited with {}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        reply["Failed"],
        "The installed Whisper model is incompatible."
    );
}

/// Finds the same ONNX Runtime shipped with the desktop, when its dependencies are installed.
fn desktop_runtime() -> Option<PathBuf> {
    let (platform, library) = match std::env::consts::OS {
        "windows" => ("win32", "onnxruntime.dll"),
        "linux" => ("linux", "libonnxruntime.so.1.21.0"),
        "macos" => ("darwin", "libonnxruntime.1.21.0.dylib"),
        _ => return None,
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        _ => return None,
    };
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../node_modules/onnxruntime-node/bin/napi-v3")
        .join(platform)
        .join(arch)
        .join(library);
    fs::canonicalize(path).ok()
}

#[test]
fn test_models_should_reuse_legacy_markers_and_refuse_concurrent_writes() {
    let profile = TemporaryProfile::new();
    let root = profile.0.join("dictation");
    let directory = root.join("model");
    fs::create_dir_all(&directory).unwrap();
    let marker = root.join("installed.json");
    let saved =
        json!({"modelId":"whisper-tiny","revision":"ff4177021cc41f7db950912b73ea4fdf7d01d8e7"});
    fs::write(&marker, saved.to_string()).unwrap();
    fs::write(directory.join("config.json"), "{}").unwrap();

    let mut app = open(&profile);
    app.request(2, json!({"type":"dictation.models.state"}));
    assert_eq!(
        reply(&app, 2)["result"],
        json!({"installedModelId":"whisper-tiny",
        "downloadingModelId":null,"progress":null,"error":null})
    );

    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(root.join("installed.lock"))
        .unwrap();
    lock.try_lock().unwrap();
    app.request(3, json!({"type":"dictation.models.remove"}));
    let blocked = reply(&app, 3);
    assert_eq!(blocked["ok"], false);
    assert_eq!(blocked["message"], "Dictation is busy.");
    assert!(marker.is_file() && directory.is_dir());

    drop(lock);
    app.request(4, json!({"type":"dictation.models.remove"}));
    let event = app.receive();
    assert_eq!(
        event["notice"]["event"]["type"], "dictation.models.state",
        "{event}"
    );
    let removed = reply(&app, 4);
    assert_eq!(removed["ok"], true, "{removed}");
    assert_eq!(removed["result"]["installedModelId"], Value::Null);
    assert!(!marker.exists() && !directory.exists());
    app.expect_clean_shutdown();
}

#[test]
fn test_recording_should_require_the_selected_model_and_keep_audio_out_of_events() {
    let profile = TemporaryProfile::new();
    fs::write(
        profile.0.join("settings.json"),
        json!({"dictation":{"enabled":true,"backend":"local",
        "modelId":"whisper-base","language":"fr"}})
        .to_string(),
    )
    .unwrap();
    let mut app = open(&profile);
    app.request(
        2,
        json!({"type":"dictation.transcribe", "input":{
            "backend":"local", "sessionId":"offline-recording", "sourceId":null,
            "audioBase64":"/f/+/wQABQA=", "language":"fr"
        }}),
    );
    let response = app.receive();
    assert_eq!(response["id"], 2, "unexpected dictation event: {response}");
    assert_eq!(response["ok"], false);
    assert_eq!(
        response["message"],
        "Download the selected dictation model first."
    );

    app.request(
        3,
        json!({"type":"dictation.models.install", "modelId":"../unlisted"}),
    );
    let unsupported = reply(&app, 3);
    assert_eq!(unsupported["ok"], false);
    assert_eq!(unsupported["message"], "Unknown dictation model.");
    app.expect_clean_shutdown();
}

/// Opens a real standalone daemon on a disposable profile.
fn open(profile: &TemporaryProfile) -> Application {
    let app = Application::spawn(&profile.0, &[]);
    let opened = reply(&app, 1);
    assert_eq!(opened["ok"], true, "{opened}");
    app
}

/// Reads the response to an isolated local dictation request.
fn reply(app: &Application, id: u64) -> Value {
    let frame = app.receive();
    assert_eq!(frame["kind"], "response", "{frame}");
    assert_eq!(frame["id"], id, "{frame}");
    frame
}
