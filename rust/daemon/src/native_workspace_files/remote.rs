use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use opencodex_files::{MAX_FRAME_BYTES, PROTOCOL_VERSION, SourceReply, SourceRequest};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::native_runtime::Connected;
use crate::source_paths::{join_posix, normalize_posix};

use super::{Failure, FileResult, Grant};

const MAX_EXECUTABLE_BYTES: usize = 8 * 1024 * 1024;
const FILE_TIMEOUT_MS: u64 = 28_000;
const SETUP_TIMEOUT_MS: u64 = 8_000;
const SETUP_OUTPUT_CAP: usize = 16_384;
const HELPER_MISSING: i64 = 74;

const PREPARE_DIRECTORY: &str = r#"
set -eu
umask 077
cd -P "$1"
directory="${PWD%/}/opencodexui-files"
if [ ! -d "$directory" ]; then
    mkdir "$directory" || [ -d "$directory" ]
fi
[ ! -L "$directory" ]
cd -P "$directory"
[ "$PWD" = "$directory" ]
chmod 700 .
printf '%s\0' "$PWD"
"#;

const VERIFY_BINARY: &str = r#"
verify_binary() {
    [ -f "$1" ] && [ ! -L "$1" ] || return 1
    case "$3" in
        Linux) actual=$(sha256sum < "$1") || return 1 ;;
        Darwin) actual=$(shasum -a 256 < "$1") || return 1 ;;
        *) return 1 ;;
    esac
    [ "${actual%% *}" = "$2" ]
}
"#;

const CHECK_INSTALLED: &str = r#"
verify_binary "$1" "$2" "$3" && [ -x "$1" ] || exit 74
"#;

const PUBLISH_BINARY: &str = r#"
set -eu
trap 'rm -f "$1"' 0
verify_binary "$1" "$3" "$4"
chmod 700 "$1"
if [ ! -e "$2" ] && [ ! -L "$2" ]; then
    ln "$1" "$2" || verify_binary "$2" "$3" "$4"
fi
verify_binary "$2" "$3" "$4"
[ -x "$2" ]
"#;

const RUN_INSTALLED: &str = r#"
if ! verify_binary "$1" "$2" "$3" || [ ! -x "$1" ]; then
    cat >/dev/null
    exit 74
fi
exec "$1"
"#;

type Preparation = OnceLock<Result<Installation, String>>;

/// Shares a single preparation across requests for one source generation.
#[derive(Default)]
pub(crate) struct Helpers {
    installations: Mutex<HashMap<String, (u64, Arc<Preparation>)>>,
}

impl Helpers {
    /// Gets the running source's installation or prepares it exactly once concurrently.
    fn prepare(&self, client: &Connected<'_>) -> FileResult<Arc<Preparation>> {
        let prepared = {
            let mut installations = self.installations.lock().map_err(|_| {
                Failure::new(
                    "unavailable",
                    "The source file helper cache is unavailable.",
                )
            })?;
            let entry = installations
                .entry(client.source_id.clone())
                .or_insert_with(|| (client.generation(), Arc::new(Preparation::new())));
            if entry.0 != client.generation() || entry.1.get().is_some_and(Result::is_err) {
                *entry = (client.generation(), Arc::new(Preparation::new()));
            }
            entry.1.clone()
        };
        prepared
            .get_or_init(|| Installation::prepare(client).map_err(|error| error.to_string()))
            .as_ref()
            .map_err(unavailable)?;
        Ok(prepared)
    }

    /// Discards an installation when its launcher reported it disappeared before execution.
    fn forget(&self, client: &Connected<'_>, used: &Arc<Preparation>) {
        if let Ok(mut installations) = self.installations.lock()
            && installations
                .get(&client.source_id)
                .is_some_and(|(_, prepared)| Arc::ptr_eq(prepared, used))
        {
            installations.remove(&client.source_id);
        }
    }
}

/// Verifies that an operation can reach its helper before reserving a mutation in SQLite.
pub(crate) fn prepare(helpers: &Helpers, client: &Connected<'_>) -> FileResult<()> {
    helpers.prepare(client).map(drop)
}

/// Runs a request on the owning source using only backend-supplied grants.
pub(super) fn execute(
    helpers: &Helpers,
    client: &Connected<'_>,
    request: Value,
    grants: Vec<Grant>,
    before_dispatch: impl Fn() -> FileResult<()>,
) -> FileResult<Value> {
    exchange(helpers, client, request, grants, before_dispatch)?
}

/// Separates a verified filesystem response from a failed launch or lost acknowledgement.
pub(crate) fn exchange(
    helpers: &Helpers,
    client: &Connected<'_>,
    request: Value,
    grants: Vec<Grant>,
    before_dispatch: impl Fn() -> FileResult<()>,
) -> FileResult<FileResult<Value>> {
    let frame = SourceRequest {
        version: PROTOCOL_VERSION,
        request,
        grants,
    };
    let input = serde_json::to_vec(&frame).map_err(unavailable)?;
    if input.len() > MAX_FRAME_BYTES {
        return Err(Failure::new(
            "tooLarge",
            "The source file request is too large.",
        ));
    }
    // Exit 74 is reserved by the launcher for failure to verify the binary before it runs.
    for _ in 0..2 {
        let prepared = helpers.prepare(client)?;
        let installation = prepared
            .get()
            .expect("source helper was prepared")
            .as_ref()
            .map_err(unavailable)?;
        before_dispatch()?;
        let result = installation.run(client, &input).map_err(unavailable)?;
        let (status, stdout) = captured(&result).map_err(unavailable)?;
        if status == HELPER_MISSING {
            helpers.forget(client, &prepared);
            continue;
        }
        if status != 0 {
            return Err(Failure::new(
                "unavailable",
                "The source file helper stopped before reporting a result.",
            ));
        }
        let reply: SourceReply = serde_json::from_str(stdout).map_err(|_| {
            Failure::new(
                "unavailable",
                "The source file helper returned an invalid response.",
            )
        })?;
        if reply.version != PROTOCOL_VERSION {
            return Err(Failure::new(
                "unsupported",
                "Incompatible source file protocol.",
            ));
        }
        return Ok(reply.result);
    }
    Err(Failure::new(
        "unavailable",
        "The verified source file helper could not be started.",
    ))
}

enum Installation {
    Posix(PosixInstallation),
    Windows(windows::Installation),
}

impl Installation {
    /// Selects the launcher from the source's filesystem, independently of the desktop OS.
    fn prepare(client: &Connected<'_>) -> io::Result<Self> {
        if client.paths.is_windows(client.codex_home()?) {
            return windows::Installation::prepare(client).map(Self::Windows);
        }
        PosixInstallation::prepare(client).map(Self::Posix)
    }

    /// Sends the same bounded file request to either verified launcher.
    fn run(&self, client: &Connected<'_>, input: &[u8]) -> io::Result<Value> {
        match self {
            Self::Posix(installation) => installation.run(client, input),
            Self::Windows(installation) => installation.run(client, input),
        }
    }
}

struct PosixInstallation {
    directory: String,
    executable: String,
    digest: String,
    system: String,
}

impl PosixInstallation {
    /// Selects the bundled binary for the source and publishes it if necessary.
    fn prepare(client: &Connected<'_>) -> io::Result<Self> {
        let (system, platform) = source_platform(client)?;
        let binary = bundled_binary(platform, "opencodex-files")?;
        let digest = format!("{:x}", Sha256::digest(&binary));
        let directory = prepare_directory(client)?;
        let installation = Self {
            executable: join_posix(&directory, &format!("opencodex-files-{digest}")),
            directory,
            digest,
            system,
        };
        let check = checked_script(CHECK_INSTALLED);
        let ready = client.process_with_output_cap(
            &installation.directory,
            &installation.args(&check),
            SETUP_TIMEOUT_MS,
            SETUP_OUTPUT_CAP,
        )?;
        match captured(&ready)?.0 {
            0 => Ok(installation),
            HELPER_MISSING => {
                installation.publish(client, &binary)?;
                Ok(installation)
            }
            _ => Err(io::Error::other(
                "Could not verify the installed source file helper.",
            )),
        }
    }

    /// Publishes an executable only after verifying the complete transferred bytes.
    fn publish(&self, client: &Connected<'_>, binary: &[u8]) -> io::Result<()> {
        let staged = join_posix(&self.directory, &format!(".upload-{}", Uuid::new_v4()));
        let uploaded = client.call(
            "opencodex/fs/writeFile",
            json!({"path":staged,"dataBase64":STANDARD.encode(binary)}),
        );
        if let Err(error) = uploaded {
            let _ = client.process(&self.directory, &["rm", "-f", &staged], SETUP_TIMEOUT_MS);
            return Err(error);
        }
        let publish = checked_script(PUBLISH_BINARY);
        let result = client.process_with_output_cap(
            &self.directory,
            &[
                "sh",
                "-c",
                &publish,
                "opencodex-files",
                &staged,
                &self.executable,
                &self.digest,
                &self.system,
            ],
            SETUP_TIMEOUT_MS,
            SETUP_OUTPUT_CAP,
        )?;
        if captured(&result)?.0 != 0 {
            return Err(io::Error::other(
                "Could not publish the verified source file helper.",
            ));
        }
        Ok(())
    }

    /// Invokes the checked executable by absolute source path and sends its JSON over stdin.
    fn run(&self, client: &Connected<'_>, input: &[u8]) -> io::Result<Value> {
        let launch = checked_script(RUN_INSTALLED);
        client.process_with_input(
            &self.directory,
            &self.args(&launch),
            FILE_TIMEOUT_MS,
            MAX_FRAME_BYTES,
            input,
        )
    }

    /// Passes executable, checksum and source family as separate shell arguments.
    fn args<'a>(&'a self, script: &'a str) -> [&'a str; 7] {
        [
            "sh",
            "-c",
            script,
            "opencodex-files",
            &self.executable,
            &self.digest,
            &self.system,
        ]
    }
}

/// Chooses an exact packaged platform without interpreting remote paths on the desktop.
fn source_platform(client: &Connected<'_>) -> io::Result<(String, &'static str)> {
    let result =
        client.process_with_output_cap("/", &["uname", "-s", "-m"], SETUP_TIMEOUT_MS, 200)?;
    let (status, output) = captured(&result)?;
    let fields = output.split_whitespace().collect::<Vec<_>>();
    let platform = match (status, fields.as_slice()) {
        (0, ["Linux", "x86_64"]) => "linux-x64",
        (0, ["Linux", "aarch64" | "arm64"]) => "linux-arm64",
        (0, ["Darwin", "x86_64"]) => "darwin-x64",
        (0, ["Darwin", "arm64"]) => "darwin-arm64",
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "No Rust file helper is available for this source platform.",
            ));
        }
    };
    Ok((fields[0].into(), platform))
}

/// Loads the helper from trusted desktop resources with a finite transfer size.
fn bundled_binary(platform: &str, executable: &str) -> io::Result<Vec<u8>> {
    let directory = if let Some(directory) = std::env::var_os("OPENCODEX_SOURCE_FILES_DIR") {
        let directory = PathBuf::from(directory);
        if !directory.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "The source file helper directory must be absolute.",
            ));
        }
        directory
    } else {
        let daemon = std::env::current_exe()?;
        daemon
            .parent()
            .ok_or_else(|| io::Error::other("The daemon has no resource directory."))?
            .join("source-files")
    };
    let path = directory.join(platform).join(executable);
    let file = File::open(path).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("Could not open the bundled file helper for {platform}: {error}"),
        )
    })?;
    let mut bytes = Vec::new();
    file.take((MAX_EXECUTABLE_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.is_empty() || bytes.len() > MAX_EXECUTABLE_BYTES {
        return Err(io::Error::other("Invalid source file helper size."));
    }
    Ok(bytes)
}

/// Opens a private installation directory under the source's physical Codex home.
fn prepare_directory(client: &Connected<'_>) -> io::Result<String> {
    let home = normalize_posix(client.codex_home()?)?;
    let result = client.process_with_output_cap(
        "/",
        &["sh", "-c", PREPARE_DIRECTORY, "opencodex-files", &home],
        SETUP_TIMEOUT_MS,
        SETUP_OUTPUT_CAP,
    )?;
    let (status, output) = captured(&result)?;
    let directory = output
        .strip_suffix('\0')
        .filter(|directory| status == 0 && directory.ends_with("/opencodexui-files"))
        .ok_or_else(|| io::Error::other("Unable to prepare source file helper storage."))?;
    normalize_posix(directory)
}

/// Reuses one source-side checksum check for discovery, installation and invocation.
fn checked_script(action: &str) -> String {
    format!("{VERIFY_BINARY}\n{action}")
}

/// Rejects missing or truncated source process replies before parsing their payload.
fn captured(result: &Value) -> io::Result<(i64, &str)> {
    if result["stdoutCapReached"] != false || result["stderrCapReached"] != false {
        return Err(io::Error::other(
            "The source file helper response was truncated.",
        ));
    }
    let status = result["exitCode"]
        .as_i64()
        .ok_or_else(|| io::Error::other("Missing source file helper exit code."))?;
    let stdout = result["stdout"]
        .as_str()
        .ok_or_else(|| io::Error::other("Missing source file helper response."))?;
    Ok((status, stdout))
}

/// Distinguishes launch or connection failures from errors reported by the filesystem engine.
fn unavailable(error: impl std::fmt::Display) -> Failure {
    Failure::new("unavailable", &error.to_string())
}
mod windows;
