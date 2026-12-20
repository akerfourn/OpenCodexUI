use std::ffi::OsString;
#[cfg(target_os = "linux")]
use std::io;
use std::process::Command;
use std::time::Duration;

use super::{Capabilities, Policy, Priority};
use crate::child_process::capture;
use crate::source_launch::Launch;

const SCOPE_ARGS: &[&str] = &[
    "--user",
    "--scope",
    "--quiet",
    "--collect",
    "--expand-environment=no",
];

/// Builds the process group launch, retaining the selected executable and its literal arguments.
pub(super) fn command(policy: Policy, mut launch: Launch) -> Launch {
    // Both niceness and cgroup weight matter when the group has a quota of its own.
    let priority = match policy.priority {
        Priority::Normal => None,
        Priority::Low => Some(("10", "--property=CPUWeight=25")),
        Priority::Idle => Some(("19", "--property=CPUWeight=1")),
    };
    if let Some((increment, _)) = priority {
        launch = wrap(
            "/usr/bin/nice",
            vec!["-n".into(), increment.into(), "--".into()],
            launch,
        );
    }
    if let Some(percent) = policy.cpu_limit_percent {
        let cpu_count = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
        let mut args = SCOPE_ARGS.iter().map(OsString::from).collect::<Vec<_>>();
        if let Some((_, weight)) = priority {
            args.push(weight.into());
        }
        args.extend([
            format!("--property=CPUQuota={}%", percent as usize * cpu_count).into(),
            "--".into(),
        ]);
        launch = wrap("systemd-run", args, launch);
    }
    launch
}

/// Prepends an OS adapter without converting the original executable or arguments through a shell.
fn wrap(adapter: &str, mut prefix: Vec<OsString>, launch: Launch) -> Launch {
    prefix.push(launch.executable);
    prefix.extend(launch.args);
    Launch {
        executable: adapter.into(),
        args: prefix,
    }
}

/// Tests inherited niceness and, where supported, effective cgroup enforcement.
pub(super) fn detect() -> Capabilities {
    let mut nice = Command::new("/usr/bin/nice");
    nice.args(["-n", "0", "/usr/bin/true"]);
    let priority = if cfg!(any(target_os = "linux", target_os = "macos")) {
        probe(nice)
    } else {
        false
    };
    #[cfg(target_os = "linux")]
    let cpu_limit = std::env::current_exe().is_ok_and(|executable| {
        let mut command = Command::new("systemd-run");
        command
            .args(SCOPE_ARGS)
            .args(["--property=CPUQuota=100%", "--"])
            .arg(executable)
            .arg("--source-cpu-probe");
        probe(command)
    });
    #[cfg(not(target_os = "linux"))]
    let cpu_limit = false;
    let reason = if cfg!(target_os = "linux") {
        "systemdUnavailable"
    } else {
        "platformUnsupported"
    };
    Capabilities {
        priority,
        cpu_limit,
        cpu_limit_unavailable_reason: (!cpu_limit).then_some(reason),
    }
}

/// Bounds optional host probes and discards tool output.
fn probe(command: Command) -> bool {
    capture(command, Duration::from_secs(5), 64 * 1024).is_ok_and(|result| result.status.success())
}

/// Reads the probe process's real cgroup quota after systemd accepted the scope properties.
#[cfg(target_os = "linux")]
pub(crate) fn probe_current_cpu_group() -> io::Result<()> {
    use std::{fs, path::Path};

    let group = fs::read_to_string("/proc/self/cgroup")?;
    let relative = group
        .lines()
        .find_map(|line| line.strip_prefix("0::/"))
        .ok_or_else(|| io::Error::other("The process is outside a cgroup v2 hierarchy."))?;
    if Path::new(relative)
        .components()
        .any(|component| !matches!(component, std::path::Component::Normal(_)))
    {
        return Err(io::Error::other("Unexpected relative CPU cgroup path."));
    }
    let quota = fs::read_to_string(Path::new("/sys/fs/cgroup").join(relative).join("cpu.max"))?;
    let mut values = quota.split_whitespace().map(str::parse::<u64>);
    if let (Some(Ok(maximum)), Some(Ok(period))) = (values.next(), values.next())
        && maximum == period
        && period > 0
    {
        return Ok(());
    }
    Err(io::Error::other(
        "The CPU scope did not enforce the requested quota.",
    ))
}
