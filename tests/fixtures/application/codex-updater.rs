use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};
use std::thread;
use std::time::{Duration, Instant};

/// Stands in for a standalone Codex CLI, writing only into the integration test profile.
fn main() -> io::Result<ExitCode> {
    let profile = env::var_os("OPENCODEX_TEST_UPDATE_PROFILE").expect("isolated updater profile");
    let profile = Path::new(&profile);
    let args: Vec<_> = env::args().skip(1).collect();
    if args == ["--fixture-descendant"] {
        heartbeat(profile)?;
        return Ok(ExitCode::SUCCESS);
    }
    assert_eq!(args.len(), 3);
    assert_eq!(&args[..2], &["--fixture", "literal option"]);
    match args[2].as_str() {
        "--version" => {
            if profile.join("update-running").exists() {
                fs::write(profile.join("probe-during-update"), "unexpected")?;
            }
            println!(
                "codex-cli {}",
                fs::read_to_string(profile.join("installed-version"))?
            );
            Ok(ExitCode::SUCCESS)
        }
        "app-server" => serve(profile),
        "update" => update(profile),
        _ => panic!("Unexpected Codex fixture command"),
    }
}

/// Forwards a normal app-server session to the existing test protocol implementation.
fn serve(profile: &Path) -> io::Result<ExitCode> {
    record(profile, b"opened\n")?;
    let status = Command::new(env::var_os("OPENCODEX_TEST_NODE").unwrap())
        .arg(env::var_os("OPENCODEX_TEST_CODEX_FIXTURE").unwrap())
        .arg(profile.join("transcript.json"))
        .status()?;
    record(profile, b"closed\n")?;
    Ok(if status.success() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// Models update, verification failure and interruption without touching an installed Codex.
fn update(profile: &Path) -> io::Result<ExitCode> {
    let lifecycle = fs::read_to_string(profile.join("lifecycle")).unwrap_or_default();
    assert_ne!(
        lifecycle.lines().last(),
        Some("opened"),
        "installer ran while the server was live"
    );
    let mode = fs::read_to_string(profile.join("update-mode"))?;
    record(profile, b"updater\n")?;
    fs::write(profile.join("update-running"), "")?;
    let mut descendant = if mode == "interrupt" {
        Some(
            Command::new(env::current_exe()?)
                .arg("--fixture-descendant")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()?,
        )
    } else {
        None
    };
    if matches!(mode.as_str(), "hold" | "interrupt") {
        let deadline = Instant::now() + Duration::from_secs(12);
        while !profile.join("continue-update").exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
    }
    if let Some(process) = descendant.as_mut() {
        let _ = process.kill();
        let _ = process.wait();
    }
    fs::remove_file(profile.join("update-running"))?;
    if mode == "failure" {
        eprintln!("fixture installer error");
        return Ok(ExitCode::from(42));
    }
    if mode != "pinned" {
        fs::write(profile.join("installed-version"), "0.170.0")?;
        fs::write(
            profile.join("docker-containers.json"),
            r#"{"codexVersion":"0.170.0"}"#,
        )?;
    }
    Ok(ExitCode::SUCCESS)
}

/// Leaves evidence only while the updater's helper process is still scheduled.
fn heartbeat(profile: &Path) -> io::Result<()> {
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(profile.join("descendant-heartbeat"))?;
    let deadline = Instant::now() + Duration::from_secs(12);
    while Instant::now() < deadline {
        file.write_all(b".")?;
        thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

/// Appends a lifecycle observation in the owned fixture directory.
fn record(profile: &Path, event: &[u8]) -> io::Result<()> {
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(profile.join("lifecycle"))?
        .write_all(event)
}
