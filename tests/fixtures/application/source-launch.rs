use std::env;
use std::error::Error;
use std::path::PathBuf;
use std::process::{Command, ExitCode};

/// Stands in for OpenSSH or wsl.exe without contacting a host or starting a distribution.
fn main() -> Result<ExitCode, Box<dyn Error>> {
    let exe = env::current_exe()?;
    let launcher = exe
        .file_stem()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let args = env::args().skip(1).collect::<Vec<_>>();
    let (fixture, operation) = match launcher {
        "ssh" => ssh_fixture(&args),
        "wsl" => wsl_fixture(&args),
        "custom-source" => {
            assert_eq!(args.len(), 2);
            let fixture = match args[0].as_str() {
                "fixture option" => "ssh-second",
                "windows fixture" => "custom-windows",
                "native Windows fixture" => "win-native",
                _ => panic!("Unexpected custom source fixture"),
            };
            (fixture, args[1].as_str())
        }
        name if name.starts_with("files-") => {
            assert!(args.is_empty(), "the source helper receives its request through stdin");
            let status = Command::new(env::var_os("OPENCODEX_TEST_HELPER_DAEMON").unwrap())
                .arg("--source-files-stdio")
                .status()?;
            return Ok(if status.success() {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            });
        }
        name => panic!("Unexpected source launcher {name}"),
    };
    if operation == "--version" {
        println!("codex-cli 0.148.0");
        return Ok(ExitCode::SUCCESS);
    }
    assert_eq!(operation, "app-server");
    let fixture_root =
        PathBuf::from(env::var_os("OPENCODEX_TEST_SOURCE_FIXTURES").unwrap()).join(fixture);
    assert!(fixture_root.is_dir());
    let status = Command::new(env::var_os("OPENCODEX_TEST_NODE").unwrap())
        .arg(env::var_os("OPENCODEX_TEST_CODEX_FIXTURE").unwrap())
        .arg(fixture_root.join("transcript.json"))
        .env("OPENCODEX_TEST_REMOTE_FS", fixture_root.join("filesystem"))
        .env("OPENCODEX_TEST_REMOTE_NAME", fixture)
        .status()?;
    Ok(if status.success() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// Confirms the transport parameters and limits connections to this test's named fixtures.
fn ssh_fixture(args: &[String]) -> (&'static str, &str) {
    assert_eq!(
        &args[..5],
        &["-T", "-o", "BatchMode=yes", "-o", "ConnectTimeout=10"]
    );
    let end = args.iter().position(|arg| arg == "--").unwrap();
    assert_eq!(args.len(), end + 3);
    let operation = source_operation(&args[end + 2]);
    let fixture = match args[end + 1].as_str() {
        "first.invalid" => {
            assert_eq!(
                &args[5..end],
                &[
                    "-p",
                    "2202",
                    "-l",
                    "fixture-user",
                    "-i",
                    "fixture keys/id_ed25519"
                ]
            );
            "ssh-first"
        }
        "second.invalid" => "ssh-second",
        "windows.invalid" => "ssh-windows",
        _ => panic!("Attempt to leave the synthetic SSH fixtures"),
    };
    (fixture, operation)
}

/// Confirms the configured distribution and the complete shell command stay single arguments.
fn wsl_fixture(args: &[String]) -> (&'static str, &str) {
    assert_eq!(
        &args[..7],
        &[
            "--distribution",
            "Fixture Linux",
            "--cd",
            "~",
            "--exec",
            "sh",
            "-c"
        ]
    );
    assert_eq!(args.len(), 8);
    ("wsl-second", source_operation(&args[7]))
}

/// Keeps the complete source command and its tested quoting identical for both CLI entry points.
fn source_operation(command: &str) -> &str {
    command
        .strip_prefix("exec '$fixture path/codex' '--fixture-arg' 'with spaces' ")
        .unwrap()
}
