use std::io;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::{
    FILE_TIMEOUT_MS, HELPER_MISSING, SETUP_OUTPUT_CAP, SETUP_TIMEOUT_MS, bundled_binary, captured,
};
use crate::native_command_launch::{powershell_args, powershell_executable};
use crate::native_runtime::Connected;
use crate::source_files;
use opencodex_files::MAX_FRAME_BYTES;

const PLATFORM: &str = r#"
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
[Console]::Write((@{
    architecture = [Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString()
    localAppData = $env:LOCALAPPDATA
} | ConvertTo-Json -Compress))
"#;

const VERIFY_BINARY: &str = r#"
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
function Get-ExtendedPath([string] $path) {
    if ($path.StartsWith('\\')) { return '\\?\UNC\' + $path.Substring(2) }
    return '\\?\' + $path
}
function Open-VerifiedBinary([string] $file, [string] $digest) {
    $directory = [IO.DirectoryInfo]::new([IO.Path]::GetDirectoryName($file))
    while ($null -ne $directory) {
        $attributes = [IO.File]::GetAttributes((Get-ExtendedPath $directory.FullName))
        if (($attributes -band [IO.FileAttributes]::Directory) -eq 0 -or
            ($attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
            throw 'The source helper directory is not literal.'
        }
        $directory = $directory.Parent
    }
    $forbidden = [IO.FileAttributes]::Directory -bor [IO.FileAttributes]::ReparsePoint
    $executable = Get-ExtendedPath $file
    if (([IO.File]::GetAttributes($executable) -band $forbidden) -ne 0) {
        throw 'The source helper is not a literal file.'
    }
    $verified = [IO.File]::Open($executable, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::Read)
    try {
        $sha256 = [Security.Cryptography.SHA256]::Create()
        try { $actual = [BitConverter]::ToString($sha256.ComputeHash($verified)).Replace('-', '') }
        finally { $sha256.Dispose() }
        if ($actual -ne $digest) { throw 'The source helper checksum does not match.' }
        return $verified
    } catch {
        $verified.Dispose()
        throw
    }
}
"#;

const CHECK_INSTALLED: &str = r#"
try { $verified = Open-VerifiedBinary $helperFile $digest; $verified.Dispose() }
catch { exit 74 }
"#;

const PUBLISH_BINARY: &str = r#"
$stagedPath = Get-ExtendedPath $stagedFile
$helperPath = Get-ExtendedPath $helperFile
try {
    $verified = Open-VerifiedBinary $stagedFile $digest
    $verified.Dispose()
    if (-not [IO.File]::Exists($helperPath)) {
        try { [IO.File]::Move($stagedPath, $helperPath) }
        catch [IO.IOException] { if (-not [IO.File]::Exists($helperPath)) { throw } }
    }
    $verified = Open-VerifiedBinary $helperFile $digest
    $verified.Dispose()
} finally { [IO.File]::Delete($stagedPath) }
"#;

// Forward bytes through explicit streams because Windows does not reliably inherit redirected
// standard handles from PowerShell when it starts a hidden process.
const RUN_INSTALLED: &str = r#"
try { $verified = Open-VerifiedBinary $helperFile $digest }
catch {
    [Console]::OpenStandardInput().CopyTo([IO.Stream]::Null)
    exit 74
}
try {
    $start = [Diagnostics.ProcessStartInfo]::new((Get-ExtendedPath $helperFile))
    $start.UseShellExecute = $false
    $start.CreateNoWindow = $true
    $start.RedirectStandardInput = $true
    $start.RedirectStandardOutput = $true
    $start.RedirectStandardError = $true
    $process = [Diagnostics.Process]::Start($start)
    try {
        $stdout = $process.StandardOutput.BaseStream.CopyToAsync([Console]::OpenStandardOutput())
        $stderr = $process.StandardError.BaseStream.CopyToAsync([Console]::OpenStandardError())
        $inputStream = $process.StandardInput.BaseStream
        try { [Console]::OpenStandardInput().CopyTo($inputStream) }
        finally { $inputStream.Dispose() }
        [Threading.Tasks.Task]::WaitAll([Threading.Tasks.Task[]] @($stdout, $stderr))
        $process.WaitForExit()
        exit $process.ExitCode
    } finally {
        try { if (-not $process.HasExited) { $process.Kill() } }
        finally { $process.Dispose() }
    }
} finally { $verified.Dispose() }
"#;

/// Keeps the checked Windows executable and its source-owned launch directory together.
pub(super) struct Installation {
    program: &'static str,
    directory: String,
    executable: String,
    digest: String,
}

impl Installation {
    /// Picks the source architecture and publishes the matching bundled executable.
    pub fn prepare(client: &Connected<'_>) -> io::Result<Self> {
        let home = client.paths.normalize(client.codex_home()?)?;
        let program = powershell_executable(client, &home, None)?;
        let (platform, local_app_data) = probe_platform(client, &home, program)?;
        let binary = bundled_binary(platform, "opencodex-files.exe")?;
        let digest = format!("{:x}", Sha256::digest(&binary));
        let filename = format!("files-{}.exe", &digest[..16]);
        let (directory, executable) =
            install_location(client, &home, local_app_data.as_deref(), &filename)?;
        let installation = Self {
            program,
            directory,
            executable,
            digest,
        };
        let result = installation.setup(client, CHECK_INSTALLED, None)?;
        match captured(&result)?.0 {
            0 => Ok(installation),
            HELPER_MISSING => {
                installation.publish(client, &binary)?;
                Ok(installation)
            }
            _ => Err(io::Error::other(
                "Could not verify the installed Windows file helper.",
            )),
        }
    }

    /// Transfers a temporary binary and replaces no existing source entry.
    fn publish(&self, client: &Connected<'_>, binary: &[u8]) -> io::Result<()> {
        let staged = client
            .paths
            .join(&self.directory, &format!(".upload-{}", Uuid::new_v4()));
        if let Err(error) = client.call(
            "opencodex/fs/writeFile",
            json!({"path":staged,"dataBase64":STANDARD.encode(binary)}),
        ) {
            let _ = self.setup(
                client,
                "[IO.File]::Delete((Get-ExtendedPath $stagedFile))",
                Some(&staged),
            );
            return Err(error);
        }
        let result = self.setup(client, PUBLISH_BINARY, Some(&staged))?;
        if captured(&result)?.0 != 0 {
            return Err(io::Error::other(
                "Could not publish the verified Windows file helper.",
            ));
        }
        Ok(())
    }

    /// Launches a checked executable and passes the original UTF-8 bytes over its stdin.
    pub fn run(&self, client: &Connected<'_>, input: &[u8]) -> io::Result<Value> {
        let argv = self.args(RUN_INSTALLED, None);
        client.process_with_input(
            &self.directory,
            &argument_refs(&argv),
            FILE_TIMEOUT_MS,
            MAX_FRAME_BYTES,
            input,
        )
    }

    /// Runs one short setup action with bounded output.
    fn setup(
        &self,
        client: &Connected<'_>,
        action: &str,
        staged: Option<&str>,
    ) -> io::Result<Value> {
        let argv = self.args(action, staged);
        client.process_with_output_cap(
            &self.directory,
            &argument_refs(&argv),
            SETUP_TIMEOUT_MS,
            SETUP_OUTPUT_CAP,
        )
    }

    /// Encodes the complete script with literal path values and no nested shell quoting.
    fn args(&self, action: &str, staged: Option<&str>) -> Vec<String> {
        let mut script = format!(
            "{VERIFY_BINARY}\n$helperFile = {}\n$digest = '{}'\n",
            literal(&self.executable),
            self.digest
        );
        if let Some(staged) = staged {
            script.push_str(&format!("$stagedFile = {}\n", literal(staged)));
        }
        script.push_str(action);
        powershell_args(self.program, &script)
    }
}

/// Resolves Windows architecture on the source, including a shell running under emulation.
fn probe_platform(
    client: &Connected<'_>,
    home: &str,
    program: &str,
) -> io::Result<(&'static str, Option<String>)> {
    let args = powershell_args(program, PLATFORM);
    let result = client.process_with_output_cap(
        home,
        &argument_refs(&args),
        SETUP_TIMEOUT_MS,
        SETUP_OUTPUT_CAP,
    )?;
    let (status, stdout) = captured(&result)?;
    let info: Value = serde_json::from_str(stdout).map_err(io::Error::other)?;
    let platform = match (status, info["architecture"].as_str()) {
        (0, Some("X64")) => "win32-x64",
        (0, Some("Arm64")) => "win32-arm64",
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "No Rust file helper is available for this Windows source.",
            ));
        }
    };
    Ok((platform, info["localAppData"].as_str().map(str::to_owned)))
}

/// Keeps the executable within the Windows process launch limit, using per-user storage if needed.
fn install_location(
    client: &Connected<'_>,
    home: &str,
    local_app_data: Option<&str>,
    filename: &str,
) -> io::Result<(String, String)> {
    let paths = client.paths;
    let mut parent = home.to_owned();
    let mut directory = paths.join(&parent, "opencodexui-files");
    let mut executable = paths.join(&directory, filename);
    if !fits_process_path(&executable) {
        let app_data = local_app_data.ok_or_else(no_launch_path)?;
        let app_data = paths.normalize(app_data)?;
        if !paths.is_windows(&app_data) {
            return Err(no_launch_path());
        }
        parent = paths.join(&app_data, "OpenCodexUI");
        directory = paths.join(&parent, "source-files");
        executable = paths.join(&directory, filename);
        if !fits_process_path(&executable) {
            return Err(no_launch_path());
        }
        source_files::literal_directory(client, &app_data)?;
        source_files::ensure_remote_directory(client, &parent)?;
    }
    source_files::literal_directory(client, &parent)?;
    source_files::ensure_remote_directory(client, &directory)?;
    Ok((directory, executable))
}

/// Accounts for the extended path prefix and terminator passed to Windows' process launcher.
fn fits_process_path(path: &str) -> bool {
    let overhead = if path.starts_with(r"\\") { 7 } else { 5 };
    path.encode_utf16().count() + overhead <= 260
}

/// Explains why the source needs an executable location closer to its volume root.
fn no_launch_path() -> io::Error {
    io::Error::other(
        "The Windows source file helper needs a shorter location in Codex home or LOCALAPPDATA.",
    )
}

/// Quotes an already validated source path as one PowerShell string.
fn literal(path: &str) -> String {
    format!("'{}'", path.replace('\'', "''"))
}

/// Borrows the owned arguments for the source process transport.
fn argument_refs(args: &[String]) -> Vec<&str> {
    args.iter().map(String::as_str).collect()
}
