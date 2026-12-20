use std::ffi::{OsStr, OsString};
use std::io;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use serde_json::Value;

use crate::application_catalog::Source;
use crate::application_wire::invalid;
use crate::child_process::capture;
use crate::source_launch::{Launch, configured_command, launcher, split_command, wsl_prefix};

const PROBE_WSL: &str = "set -eu\n\
    requested=\"$1\"\n\
    case \"$requested\" in '~/'*) requested=\"$HOME/${requested#??}\" ;; esac\n\
    selected=$(command -v \"$requested\")\n\
    [ -f \"$selected\" ] && [ -x \"$selected\" ]\n\
    canonical=$(readlink -f -- \"$selected\")\n\
    printf '%s\\0%s\\0%s\\0' \"$selected\" \"$canonical\" \"${WSL_DISTRO_NAME:-}\"";

struct WslTarget {
    executable: OsString,
    prefix: Vec<OsString>,
    codex: Vec<OsString>,
}

/// Resolves only standalone installations in the operating system where their CLI runs.
pub(super) fn resolve(source: &Source, settings: &Value) -> io::Result<Option<Launch>> {
    if source.kind == "wsl" {
        if !cfg!(windows) {
            return Ok(None);
        }
        return WslTarget {
            executable: launcher("wsl.exe"),
            prefix: wsl_prefix(&source.settings)?
                .into_iter()
                .map(OsString::from)
                .collect(),
            codex: split_command(configured_command(&source.settings))?
                .into_iter()
                .map(OsString::from)
                .collect(),
        }
        .resolve();
    }
    if !matches!(source.kind.as_str(), "local" | "custom") {
        return Ok(None);
    }
    let launch = Launch::host_cli(source, settings)?;
    if source.kind == "custom" && cfg!(windows) && is_wsl(&launch.executable) {
        return match custom_wsl(launch) {
            Some(target) => target.resolve(),
            None => Ok(None),
        };
    }
    if !source.has_local_access() {
        return Ok(None);
    }
    local(launch)
}

/// Uses the launcher's selected path, checking that its executable still belongs to the standalone tree.
fn local(mut launch: Launch) -> io::Result<Option<Launch>> {
    let selected = Path::new(&launch.executable);
    if !selected.is_absolute() {
        return Ok(None);
    }
    let canonical = match selected.canonicalize() {
        Ok(path) => path,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let canonical = canonical.to_string_lossy().replace('\\', "/");
    if !standalone(&canonical, cfg!(windows)) || !selected.is_file() || !direct_codex(&launch.args)
    {
        return Ok(None);
    }
    launch.args.push("update".into());
    Ok(Some(launch))
}

/// Identifies the Windows WSL launcher separately from the Linux command it will run.
fn is_wsl(executable: &OsStr) -> bool {
    executable
        .to_str()
        .and_then(|path| path.rsplit(['/', '\\']).next())
        .is_some_and(|name| {
            name.eq_ignore_ascii_case("wsl") || name.eq_ignore_ascii_case("wsl.exe")
        })
}

/// Retains the distro, login and directory arguments of a direct custom WSL command.
fn custom_wsl(launch: Launch) -> Option<WslTarget> {
    let mut args = launch.args.into_iter().peekable();
    let mut prefix = Vec::new();
    while let Some(argument) = args.peek().and_then(|value| value.to_str()) {
        if matches!(argument, "--" | "--exec" | "-e") {
            args.next();
            break;
        }
        if !argument.starts_with('-') {
            break;
        }
        if !matches!(argument, "--distribution" | "-d" | "--user" | "-u" | "--cd") {
            return None;
        }
        prefix.push(args.next()?);
        let value = args.next()?;
        if !valid_argument(&value) || value.to_str().is_some_and(|value| value.starts_with('-')) {
            return None;
        }
        prefix.push(value);
    }
    Some(WslTarget {
        executable: launch.executable,
        prefix,
        codex: args.collect(),
    })
}

impl WslTarget {
    /// Checks the executable in its own distribution and pins the same distribution for the update.
    fn resolve(self) -> io::Result<Option<Launch>> {
        let Some((executable, arguments)) = self.codex.split_first() else {
            return Ok(None);
        };
        if !valid_argument(executable)
            || executable
                .to_str()
                .is_some_and(|text| text.starts_with('-'))
            || !direct_codex(arguments)
        {
            return Ok(None);
        }
        let mut probe = Command::new(&self.executable);
        probe
            .args(&self.prefix)
            .args([
                "--exec",
                "sh",
                "-c",
                PROBE_WSL,
                "opencodex-installation-probe",
            ])
            .arg(executable);
        let result = capture(probe, Duration::from_secs(5), 64 * 1024)?;
        if !result.status.success() {
            return Err(invalid(
                "Codex could not be located in the selected WSL distribution.",
            ));
        }
        let response = std::str::from_utf8(&result.stdout.bytes).map_err(io::Error::other)?;
        let fields = response.split('\0').collect::<Vec<_>>();
        let [selected, canonical, distro, ""] = fields.as_slice() else {
            return Err(invalid("Invalid WSL installation detection response."));
        };
        let (selected, canonical, distro) = (*selected, *canonical, *distro);
        if result.stdout.truncated
            || !native_linux(selected)
            || !native_linux(canonical)
            || !standalone(canonical, false)
        {
            return Ok(None);
        }
        let mut args = self.prefix;
        if !args
            .iter()
            .any(|arg| arg == "--distribution" || arg == "-d")
        {
            if distro.is_empty() || distro.starts_with('-') || distro.chars().any(char::is_control)
            {
                return Err(invalid("WSL did not identify the selected distribution."));
            }
            args.extend(["--distribution".into(), distro.into()]);
        }
        args.extend(["--exec".into(), selected.into()]);
        args.extend(arguments.iter().cloned());
        args.push("update".into());
        Ok(Some(Launch {
            executable: self.executable,
            args,
        }))
    }
}

/// Accepts configured flags but refuses commands already bound to another CLI entry point.
fn direct_codex(arguments: &[OsString]) -> bool {
    arguments.iter().all(|arg| {
        arg != "app-server"
            && arg != "update"
            && arg
                .to_str()
                .is_some_and(|text| !text.contains(['\0', '\r', '\n']))
    })
}

/// Keeps a configured command argument representable in both process and WSL boundaries.
fn valid_argument(value: &OsStr) -> bool {
    value
        .to_str()
        .is_some_and(|text| !text.is_empty() && !text.contains(['\0', '\r', '\n']))
}

/// Matches the standalone directory components used by the Codex installer.
fn standalone(path: &str, windows: bool) -> bool {
    let path = if windows {
        path.to_ascii_lowercase()
    } else {
        path.to_owned()
    };
    path.contains("/.codex/packages/standalone/")
}

/// Rejects Windows interop paths even when they are visible from the Linux distribution.
fn native_linux(path: &str) -> bool {
    let lowercase = path.to_ascii_lowercase();
    let on_windows_drive = path.strip_prefix("/mnt/").is_some_and(
        |part| matches!(part.as_bytes(), [letter, b'/', ..] if letter.is_ascii_alphabetic()),
    );
    !on_windows_drive
        && !path.contains(['\r', '\n'])
        && ![".exe", ".cmd", ".bat", ".ps1"]
            .iter()
            .any(|ext| lowercase.ends_with(ext))
        && crate::source_paths::normalize_posix(path).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_custom_wsl_update_should_preserve_the_selected_distribution_and_user() {
        let launch = Launch {
            executable: "wsl.exe".into(),
            args: [
                "--distribution",
                "Test distro",
                "-u",
                "fixture-user",
                "--cd",
                "~",
                "--exec",
                "~/bin/codex",
                "--profile",
                "test option",
            ]
            .into_iter()
            .map(OsString::from)
            .collect(),
        };
        let target = custom_wsl(launch).unwrap();
        assert_eq!(
            target.prefix,
            [
                "--distribution",
                "Test distro",
                "-u",
                "fixture-user",
                "--cd",
                "~"
            ]
        );
        assert_eq!(target.codex, ["~/bin/codex", "--profile", "test option"]);
    }

    #[test]
    fn test_wsl_installation_should_only_accept_native_linux_standalone_paths() {
        let linux = "/home/fixture/.codex/packages/standalone/current/bin/codex";
        assert!(native_linux(linux));
        assert!(standalone(linux, false));
        assert!(!native_linux(
            "/mnt/c/profile/.codex/packages/standalone/current/bin/codex"
        ));
        assert!(!native_linux(
            "/home/fixture/.codex/packages/standalone/current/bin/codex.exe"
        ));
        assert!(!standalone("/home/fixture/.local/bin/codex", false));
    }
}
