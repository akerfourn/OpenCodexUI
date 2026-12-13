use std::env;
use std::error::Error;
use std::path::PathBuf;
use std::process::{Command, ExitCode};

/// Stands in for OpenSSH or wsl.exe without contacting a host or starting a distribution.
fn main() -> Result<ExitCode, Box<dyn Error>> {
    let exe = env::current_exe()?;
    let launcher = exe.file_stem().and_then(|name| name.to_str()).unwrap_or_default();
    let args = env::args().skip(1).collect::<Vec<_>>();
    let fixture = match launcher {
        "ssh" => ssh_fixture(&args),
        "wsl" => wsl_fixture(&args),
        name => panic!("Unexpected source launcher {name}"),
    };
    let fixture_root = PathBuf::from(env::var_os("OPENCODEX_TEST_SOURCE_FIXTURES").unwrap()).join(fixture);
    assert!(fixture_root.is_dir());
    let status = Command::new(env::var_os("OPENCODEX_TEST_NODE").unwrap())
        .arg(env::var_os("OPENCODEX_TEST_CODEX_FIXTURE").unwrap())
        .arg(fixture_root.join("transcript.json"))
        .env("OPENCODEX_TEST_REMOTE_FS", fixture_root.join("filesystem"))
        .env("OPENCODEX_TEST_REMOTE_NAME", fixture)
        .status()?;
    Ok(if status.success() { ExitCode::SUCCESS } else { ExitCode::FAILURE })
}

/// Confirms the transport parameters and limits connections to this test's named fixtures.
fn ssh_fixture(args: &[String]) -> &'static str {
    assert_eq!(&args[..5], &["-T", "-o", "BatchMode=yes", "-o", "ConnectTimeout=10"]);
    let end = args.iter().position(|arg| arg == "--").unwrap();
    assert_eq!(args.len(), end + 3);
    assert_eq!(args[end + 2], "exec '$fixture path/codex' '--fixture-arg' 'with spaces' app-server");
    match args[end + 1].as_str() {
        "first.invalid" => {
            assert_eq!(&args[5..end], &["-p", "2202", "-l", "fixture-user", "-i", "fixture keys/id_ed25519"]);
            "ssh-first"
        }
        "second.invalid" => "ssh-second",
        "windows.invalid" => "ssh-windows",
        _ => panic!("Attempt to leave the synthetic SSH fixtures"),
    }
}

/// Confirms the configured distribution and the complete shell command stay single arguments.
fn wsl_fixture(args: &[String]) -> &'static str {
    assert_eq!(args, &["--distribution", "Fixture Linux", "--cd", "~", "--exec", "sh", "-c",
        "exec '$fixture path/codex' '--fixture-arg' 'with spaces' app-server"]);
    "wsl-second"
}
