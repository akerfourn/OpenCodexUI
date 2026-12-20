use std::collections::BTreeSet;
use std::ffi::OsString;
use std::net::Ipv6Addr;
use std::path::{Path, PathBuf};
use std::{fs, io};

use serde_json::Value;

use crate::application_catalog::Source;
use crate::application_wire::invalid;

/// A host process and its complete arguments for a single Codex transport.
pub(crate) struct Launch {
    pub executable: OsString,
    pub args: Vec<OsString>,
}

impl Launch {
    /// Builds the configured source launcher without looking for remote executables on the host.
    pub fn resolve(source: &Source, settings: &Value) -> io::Result<Self> {
        Self::for_command(source, settings, "app-server")
    }

    /// Runs CLI discovery through the same endpoint and arguments used by the app-server.
    pub fn version(source: &Source, settings: &Value) -> io::Result<Self> {
        Self::for_command(source, settings, "--version")
    }

    /// Keeps the launcher's two entry points on the same transport configuration.
    fn for_command(source: &Source, settings: &Value, argument: &str) -> io::Result<Self> {
        match source.kind.as_str() {
            "local" | "custom" => {
                let mut launch = Self::host_cli(source, settings)?;
                launch.args.push(argument.into());
                Ok(launch)
            }
            "wsl" if cfg!(windows) => wsl(&source.settings, argument),
            "wsl" => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "WSL sources require a Windows host.",
            )),
            "ssh" => ssh(&source.settings, argument),
            _ => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Invalid Codex source transport.",
            )),
        }
    }

    /// Resolves a host launcher with the same executable and prefixes as its app-server session.
    pub fn host_cli(source: &Source, settings: &Value) -> io::Result<Self> {
        if source.kind == "local" {
            local(configured_command(settings))
        } else {
            local(option(&source.settings, "command")?.unwrap_or("codex"))
        }
    }
}

/// Validates transport settings even when a configuration is saved on a different host OS.
pub(crate) fn validate_settings(kind: &str, settings: &Value) -> io::Result<()> {
    match kind {
        "local" => Ok(()),
        "custom" => local(
            option(settings, "command")?
                .ok_or_else(|| invalid("A Codex command is required for a custom source."))?,
        )
        .map(drop),
        "wsl" => wsl_args(settings, "app-server").map(drop),
        "ssh" => ssh_args(settings, "app-server").map(drop),
        _ => Err(invalid("Invalid Codex source transport.")),
    }
}

/// Resolves a native executable with the existing PATH and Windows Codex shim discovery.
fn local(command: &str) -> io::Result<Launch> {
    if Path::new(command).is_absolute() && Path::new(command).is_file() {
        return Ok(Launch {
            executable: command.into(),
            args: Vec::new(),
        });
    }
    let mut parts = split_command(command)?.into_iter();
    let binary = parts
        .next()
        .ok_or_else(|| invalid("Codex command is empty."))?;
    let executable = if binary == "codex" {
        default_executable()
    } else {
        binary.into()
    };
    Ok(Launch {
        executable,
        args: parts.map(OsString::from).collect(),
    })
}

/// Runs the configured argv in the selected WSL distribution from its Linux home directory.
fn wsl(settings: &Value, argument: &str) -> io::Result<Launch> {
    Ok(Launch {
        executable: launcher("wsl.exe"),
        args: wsl_args(settings, argument)?
            .into_iter()
            .map(OsString::from)
            .collect(),
    })
}

/// Constructs the WSL invocation before looking for the Windows launcher.
fn wsl_args(settings: &Value, argument: &str) -> io::Result<Vec<String>> {
    let mut args = wsl_prefix(settings)?;
    args.extend([
        "--exec".into(),
        "sh".into(),
        "-c".into(),
        posix_command(settings, argument)?,
    ]);
    Ok(args)
}

/// Keeps typed WSL discovery, app-server startup and CLI updates in the same Linux context.
pub(crate) fn wsl_prefix(settings: &Value) -> io::Result<Vec<String>> {
    let mut args = Vec::new();
    if let Some(distro) = option(settings, "distro")? {
        if distro.starts_with('-') || distro.chars().any(char::is_control) {
            return Err(invalid("Invalid WSL distribution name."));
        }
        args.extend(["--distribution".into(), distro.into()]);
    }
    args.extend(["--cd".into(), "~".into()]);
    Ok(args)
}

/// Uses OpenSSH's ordinary config and key handling with a noninteractive app-server pipe.
fn ssh(settings: &Value, argument: &str) -> io::Result<Launch> {
    let name = if cfg!(windows) { "ssh.exe" } else { "ssh" };
    Ok(Launch {
        executable: launcher(name),
        args: ssh_args(settings, argument)?
            .into_iter()
            .map(OsString::from)
            .collect(),
    })
}

/// Constructs a noninteractive OpenSSH command from typed connection options.
fn ssh_args(settings: &Value, argument: &str) -> io::Result<Vec<String>> {
    let host = option(settings, "host")?
        .filter(|host| valid_host(host))
        .ok_or_else(|| invalid("Expected a valid SSH host name, alias or IP address."))?;
    let mut args = vec![
        "-T".into(),
        "-o".into(),
        "BatchMode=yes".into(),
        "-o".into(),
        "ConnectTimeout=10".into(),
    ];
    if let Some(port) = settings.get("port").filter(|port| !port.is_null()) {
        let port = port
            .as_u64()
            .filter(|port| (1..=65535).contains(port))
            .ok_or_else(|| invalid("The SSH port must be an integer between 1 and 65535."))?;
        args.extend(["-p".into(), port.to_string()]);
    }
    if let Some(user) = option(settings, "user")? {
        if user.starts_with('-')
            || !user
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_.-+@".contains(&byte))
        {
            return Err(invalid("Invalid SSH user name."));
        }
        args.extend(["-l".into(), user.into()]);
    }
    if let Some(identity) = option(settings, "identityFile")? {
        args.extend(["-i".into(), identity.into()]);
    }
    args.extend([
        "--".into(),
        host.trim_start_matches('[').trim_end_matches(']').into(),
        posix_command(settings, argument)?,
    ]);
    Ok(args)
}

/// Lets real SSH aliases, DNS and IP addresses pass without accepting options or shell tokens.
fn valid_host(host: &str) -> bool {
    let address = match host.strip_prefix('[') {
        Some(bracketed) => match bracketed.strip_suffix(']') {
            Some(address) if address.contains(':') => address,
            _ => return false,
        },
        None => host,
    };
    if address.contains(':') {
        let (ip, scope) = address.split_once('%').unwrap_or((address, ""));
        return ip.parse::<Ipv6Addr>().is_ok()
            && scope.bytes().all(host_byte)
            && (!address.contains('%') || !scope.is_empty());
    }
    !address.starts_with('-') && address.bytes().all(host_byte)
}

/// Preserves the token characters used by OpenSSH aliases, hosts and IPv6 zone identifiers.
fn host_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"_.-".contains(&byte)
}

/// Passes each configured argument as one POSIX shell word on the source, including empty values.
fn posix_command(settings: &Value, argument: &str) -> io::Result<String> {
    option(settings, "codexCommand")?;
    let argv = split_command(configured_command(settings))?;
    let (binary, args) = argv
        .split_first()
        .ok_or_else(|| invalid("Codex command is empty."))?;
    let binary = match binary.strip_prefix("~/") {
        Some(relative) => format!("\"$HOME\"/{}", shell_word(relative)),
        None if binary.is_empty() || binary.starts_with('-') => {
            return Err(invalid("Invalid Codex executable."));
        }
        None => shell_word(binary),
    };
    Ok(["exec".into(), binary]
        .into_iter()
        .chain(args.iter().map(|arg| shell_word(arg)))
        .chain([argument.into()])
        .collect::<Vec<_>>()
        .join(" "))
}

/// Escapes a single word for the shell that OpenSSH invokes on the remote host.
fn shell_word(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Reads optional literals without passing NULs to operating system process APIs.
fn option<'a>(settings: &'a Value, key: &str) -> io::Result<Option<&'a str>> {
    match settings.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) if !value.contains('\0') => {
            Ok(Some(value.trim()).filter(|value| !value.is_empty()))
        }
        _ => Err(invalid("Invalid Codex source connection setting.")),
    }
}

/// Uses the same fallback command as the desktop source configuration.
pub(crate) fn configured_command(settings: &Value) -> &str {
    settings["codexCommand"]
        .as_str()
        .map(str::trim)
        .filter(|command| !command.is_empty())
        .unwrap_or("codex")
}

/// Handles quoted paths and arguments without interpreting command substitutions.
pub(crate) fn split_command(command: &str) -> io::Result<Vec<String>> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut quote = None;
    let mut started = false;
    for character in command.chars() {
        match quote {
            Some(delimiter) if character == delimiter => quote = None,
            Some(_) => current.push(character),
            None if matches!(character, '\'' | '"') => {
                quote = Some(character);
                started = true;
            }
            None if character.is_whitespace() => {
                if started {
                    parts.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            None => {
                current.push(character);
                started = true;
            }
        }
    }
    if quote.is_some() || command.contains('\0') {
        return Err(invalid("Invalid quoted Codex command."));
    }
    if started {
        parts.push(current);
    }
    Ok(parts)
}

/// Resolves Windows PATH entries explicitly so bundled or enterprise OpenSSH installs can be used.
pub(crate) fn launcher(name: &str) -> OsString {
    if cfg!(windows)
        && let Some(path) = std::env::var_os("PATH")
        && let Some(binary) = std::env::split_paths(&path)
            .filter(|root| root.is_absolute())
            .map(|root| root.join(name))
            .find(|candidate| candidate.is_file())
    {
        return binary.into();
    }
    name.into()
}

/// Resolves the preferred native installation and retains the PATH fallback for diagnostics.
fn default_executable() -> OsString {
    if let Some(overridden) = std::env::var_os("OPENCODEX_CODEX_COMMAND") {
        return overridden;
    }
    local_candidates()
        .into_iter()
        .next()
        .unwrap_or_else(|| "codex".into())
}

/// Collects executable installations in the preference order used by the source launcher.
pub(crate) fn local_candidates() -> Vec<OsString> {
    let mut candidates = Vec::new();
    if let Some(overridden) = std::env::var_os("OPENCODEX_CODEX_COMMAND") {
        candidates.push(overridden);
    }
    if cfg!(windows) {
        for (variable, directory) in [("LOCALAPPDATA", "Volta"), ("USERPROFILE", ".volta")] {
            if let Some(profile) = std::env::var_os(variable) {
                let bin = PathBuf::from(profile).join(directory).join("bin");
                candidates.extend([
                    bin.join("codex.exe").into_os_string(),
                    bin.join("codex.cmd").into_os_string(),
                ]);
            }
        }
        path_candidates(
            &mut candidates,
            &["codex.exe", "codex.cmd", "codex.bat", "codex.com"],
        );
        if let Some(profile) = std::env::var_os("LOCALAPPDATA") {
            candidates.push(
                PathBuf::from(profile)
                    .join("OpenAI/Codex/bin/codex.exe")
                    .into(),
            );
        }
    } else {
        if let Some(home) = std::env::var_os("HOME") {
            let home = PathBuf::from(home);
            for entry in [
                ".volta/bin/codex",
                ".local/bin/codex",
                ".codex/packages/standalone/current/bin/codex",
                ".codex/packages/standalone/current/codex",
            ] {
                candidates.push(home.join(entry).into());
            }
        }
        path_candidates(&mut candidates, &["codex"]);
    }
    let mut seen = BTreeSet::new();
    candidates.retain(|candidate| {
        seen.insert(candidate.clone()) && executable_file(Path::new(candidate))
    });
    candidates
}

/// Reads only absolute PATH entries so the current checkout cannot impersonate an installed CLI.
fn path_candidates(candidates: &mut Vec<OsString>, names: &[&str]) {
    if let Some(path) = std::env::var_os("PATH") {
        for root in std::env::split_paths(&path).filter(|root| root.is_absolute()) {
            candidates.extend(names.iter().map(|name| root.join(name).into_os_string()));
        }
    }
}

/// Accepts executable regular files and installed symlinks to executable regular files.
fn executable_file(path: &Path) -> bool {
    let Ok(metadata) = fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o111 == 0 {
            return false;
        }
    }
    metadata.is_file()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_ssh_should_quote_source_arguments_and_preserve_alias_options() {
        let launch = ssh(&json!({"host":"[fe80::a%eth0]","user":"person@example.net","port":2222,
            "identityFile":"/host/fixture keys/key","codexCommand":"\"~/O'Reilly/codex\" '' '$literal'"}), "app-server").unwrap();
        assert_eq!(
            &launch.args[5..],
            &[
                "-p",
                "2222",
                "-l",
                "person@example.net",
                "-i",
                "/host/fixture keys/key",
                "--",
                "fe80::a%eth0",
                "exec \"$HOME\"/'O'\\''Reilly/codex' '' '$literal' app-server"
            ]
        );
        assert!(ssh(&json!({"host":"-ssh-option"}), "app-server").is_err());
    }

    #[test]
    fn test_wsl_should_preserve_a_distribution_name_and_source_executable() {
        let launch = wsl(
            &json!({"distro":"Linux Fixture","codexCommand":"\"/linux/Tool Box/codex\" --plain"}),
            "app-server",
        )
        .unwrap();
        assert_eq!(
            launch.args,
            [
                "--distribution",
                "Linux Fixture",
                "--cd",
                "~",
                "--exec",
                "sh",
                "-c",
                "exec '/linux/Tool Box/codex' '--plain' app-server"
            ]
        );
    }
}
