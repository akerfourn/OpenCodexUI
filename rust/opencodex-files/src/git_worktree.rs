use std::fs::OpenOptions;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::paths::{lexical_absolute, literal_directory, metadata, native_path, same_path};
use crate::{FileResult, invalid};

const MAX_GIT_OUTPUT: usize = 16_384;

#[derive(Deserialize)]
#[serde(tag = "operation", rename_all = "camelCase")]
enum Mutation {
    Create {
        checkout: String,
        common: String,
        destination: String,
        attempt: String,
        args: Vec<String>,
    },
    Move {
        target: Target,
        destination: String,
        branch: Option<String>,
    },
    Remove {
        target: Target,
        attempt: String,
        force: bool,
    },
}

#[derive(Deserialize)]
struct Target {
    checkout: String,
    common: String,
    path: String,
    admin: String,
    head: String,
}

struct Plan {
    checkout: String,
    args: Vec<String>,
    receipt: Receipt,
}

enum Receipt {
    None,
    Created {
        path: String,
        common: String,
        attempt: Uuid,
    },
    Removed {
        path: PathBuf,
        attempt: Uuid,
    },
}

/// Rechecks a journaled request on the owning filesystem before running Git once.
pub(crate) fn execute(request: &Value) -> FileResult<Value> {
    let mutation: Mutation = serde_json::from_value(request.clone()).map_err(io::Error::other)?;
    let plan = match mutation.prepare() {
        Ok(plan) => plan,
        Err(error) => return Ok(json!({"exitCode":1,"stderr":error.to_string()})),
    };
    let args: Vec<_> = plan.args.iter().map(String::as_str).collect();
    let result = git(&plan.checkout, &args)?;
    let code = result.status.code().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::Interrupted,
            "Git stopped before confirming its outcome.",
        )
    })?;
    if code == 0 {
        plan.receipt.write()?;
    }
    let stderr = &result.stderr[..result.stderr.len().min(MAX_GIT_OUTPUT)];
    Ok(json!({"exitCode":code,"stderr":String::from_utf8_lossy(stderr)}))
}

impl Mutation {
    /// Validates identities and destinations without writing any files.
    fn prepare(self) -> io::Result<Plan> {
        match self {
            Self::Create {
                checkout,
                common,
                destination,
                attempt,
                args,
            } => {
                require_checkout(&checkout, &common)?;
                require_absent(Path::new(&destination))?;
                require_creation_args(&checkout, &destination, &args)?;
                let attempt = parse_attempt(&attempt)?;
                Ok(Plan {
                    checkout,
                    args,
                    receipt: Receipt::Created {
                        path: destination,
                        common,
                        attempt,
                    },
                })
            }
            Self::Move {
                target,
                destination,
                branch,
            } => {
                let current = target.verify()?;
                if current != branch {
                    return Err(invalid("The linked branch changed before the move."));
                }
                require_absent(Path::new(&destination))?;
                let args = ["worktree", "move", "--", &target.path, &destination]
                    .map(str::to_owned)
                    .to_vec();
                Ok(Plan {
                    checkout: target.checkout,
                    args,
                    receipt: Receipt::None,
                })
            }
            Self::Remove {
                target,
                attempt,
                force,
            } => {
                let current = target.verify()?;
                if current.is_none() {
                    require_detached_commit_reachable(&target.path)?;
                }
                if !force {
                    require_clean(&target.path)?;
                }
                let attempt = parse_attempt(&attempt)?;
                let path = Path::new(&target.common)
                    .join("opencodexui-removals")
                    .join(attempt.to_string());
                require_absent(&path)?;
                let mut args = vec!["worktree".into(), "remove".into()];
                if force {
                    args.push("--force".into());
                }
                args.extend(["--".into(), target.path]);
                Ok(Plan {
                    checkout: target.checkout,
                    args,
                    receipt: Receipt::Removed { path, attempt },
                })
            }
        }
    }
}

impl Target {
    /// Pins the original repository, admin directory, HEAD and current branch to the reviewed checkout.
    fn verify(&self) -> io::Result<Option<String>> {
        require_checkout(&self.checkout, &self.common)?;
        let admin = linked_admin(&self.path, &self.common)?;
        if !same_path(&admin, &directory(&self.admin)?)
            || git_line(&self.path, &["rev-parse", "--verify", "HEAD"])? != self.head
            || metadata(&Path::new(&admin).join("locked"))?.is_some()
        {
            return Err(invalid(
                "The linked worktree changed or became locked before Git could run.",
            ));
        }
        let branch = git(&self.path, &["symbolic-ref", "--quiet", "HEAD"])?;
        match branch.status.code() {
            Some(0) => Ok(Some(trim_line(branch.stdout)?)),
            Some(1) => Ok(None),
            _ => Err(invalid("Git could not determine the worktree branch.")),
        }
    }
}

impl Receipt {
    /// Persists an exclusive receipt before returning success to the application journal.
    fn write(self) -> io::Result<()> {
        let (file, attempt) = match self {
            Self::None => return Ok(()),
            Self::Created {
                path,
                common,
                attempt,
            } => (
                Path::new(&linked_admin(&path, &common)?).join("opencodexui-creation"),
                attempt,
            ),
            Self::Removed { path, attempt } => (path, attempt),
        };
        require_absent(&file)?;
        let mut file = OpenOptions::new().create_new(true).write(true).open(file)?;
        writeln!(file, "{attempt}")?;
        file.sync_all()
    }
}

/// Starts Git directly with a fixed set of worktree operations and no inherited input.
fn git(path: &str, args: &[&str]) -> io::Result<Output> {
    let mut command = Command::new("git");
    command
        .current_dir(path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
        .args(["--no-optional-locks", "-c", "core.fsmonitor=false"])
        .args(args);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = command.spawn()?;
    let stdout = child.stdout.take().expect("Git stdout is piped");
    let stderr = child.stderr.take().expect("Git stderr is piped");
    std::thread::scope(|scope| {
        let reader = scope.spawn(|| bounded_output(stderr));
        let stdout = bounded_output(stdout);
        let status = child.wait();
        let stderr = reader
            .join()
            .map_err(|_| io::Error::other("Git output reader failed."))?;
        Ok(Output {
            status: status?,
            stdout: stdout?,
            stderr: stderr?,
        })
    })
}

/// Drains a process stream while keeping only enough bytes for verification and diagnostics.
fn bounded_output(mut stream: impl Read) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    (&mut stream)
        .take((MAX_GIT_OUTPUT + 1) as u64)
        .read_to_end(&mut bytes)?;
    io::copy(&mut stream, &mut io::sink())?;
    Ok(bytes)
}

/// Reads one complete field from a successful Git call.
fn git_line(path: &str, args: &[&str]) -> io::Result<String> {
    let output = git(path, args)?;
    if !output.status.success() {
        return Err(invalid(
            "Git could not confirm the requested checkout identity.",
        ));
    }
    trim_line(output.stdout)
}

/// Removes only the line ending, preserving spaces in literal filenames and ref names.
fn trim_line(bytes: Vec<u8>) -> io::Result<String> {
    if bytes.len() > MAX_GIT_OUTPUT {
        return Err(invalid("Git returned more data than expected."));
    }
    let text = String::from_utf8(bytes).map_err(io::Error::other)?;
    let line = text
        .strip_suffix('\n')
        .ok_or_else(|| invalid("Git returned an incomplete line."))?;
    let line = line.strip_suffix('\r').unwrap_or(line);
    if line.contains(['\r', '\n', '\0']) {
        return Err(invalid("Git returned an ambiguous line."));
    }
    Ok(line.to_owned())
}

/// Canonicalizes a directory whose complete path has already been checked for links.
fn directory(path: &str) -> io::Result<String> {
    let path = Path::new(path);
    literal_directory(path)?;
    native_path(path)
}

/// Verifies a checkout root against the original Git common directory.
fn require_checkout(path: &str, common: &str) -> io::Result<()> {
    let path = directory(path)?;
    let common = directory(common)?;
    let top = git_line(&path, &["rev-parse", "--show-toplevel"])?;
    let found = git_line(
        &path,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    if !same_path(&path, &directory(&top)?) || !same_path(&common, &directory(&found)?) {
        return Err(invalid(
            "The checkout is no longer in the original repository.",
        ));
    }
    Ok(())
}

/// Identifies an admin directory that is a direct child of the repository's worktree registry.
fn linked_admin(path: &str, common: &str) -> io::Result<String> {
    require_checkout(path, common)?;
    let admin = directory(&git_line(path, &["rev-parse", "--absolute-git-dir"])?)?;
    let registry = lexical_absolute(&Path::new(&directory(common)?).join("worktrees"))?;
    let parent = Path::new(&admin).parent().and_then(Path::to_str);
    if !parent.is_some_and(|parent| same_path(parent, &registry)) {
        return Err(invalid(
            "Expected a linked worktree of the original repository.",
        ));
    }
    Ok(admin)
}

/// Requires a literal existing parent and a destination entry that is demonstrably absent.
fn require_absent(path: &Path) -> io::Result<()> {
    lexical_absolute(path)?;
    let parent = path
        .parent()
        .ok_or_else(|| invalid("Expected a destination parent."))?;
    literal_directory(parent)?;
    if metadata(path)?.is_some() {
        return Err(invalid(
            "A destination or operation receipt already exists.",
        ));
    }
    Ok(())
}

/// Accepts only the argument forms generated for reviewed worktree creation.
fn require_creation_args(checkout: &str, destination: &str, args: &[String]) -> io::Result<()> {
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["worktree", "add", "--detach", "--", path, commit]
            if *path == destination && commit_id(commit) =>
        {
            Ok(())
        }
        ["worktree", "add", "-b", branch, "--", path, commit]
            if *path == destination && commit_id(commit) =>
        {
            require_branch(checkout, branch)
        }
        ["worktree", "add", "--", path, branch] if *path == destination => {
            require_branch(checkout, branch)
        }
        _ => Err(invalid("Invalid Git worktree creation arguments.")),
    }
}

/// Checks a complete commit ID before passing it to Git.
fn commit_id(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Recognizes only branch names that Git accepts in the source repository.
fn require_branch(checkout: &str, branch: &str) -> io::Result<()> {
    if branch.starts_with('-')
        || branch == "HEAD"
        || !git(
            checkout,
            &["check-ref-format", &format!("refs/heads/{branch}")],
        )?
        .status
        .success()
    {
        return Err(invalid("Invalid Git worktree branch."));
    }
    Ok(())
}

/// Confirms a detached HEAD would remain reachable after the worktree is removed.
fn require_detached_commit_reachable(path: &str) -> io::Result<()> {
    let refs = git(
        path,
        &[
            "for-each-ref",
            "--contains=HEAD",
            "--format=%(refname)",
            "refs/heads/",
            "refs/tags/",
        ],
    )?;
    if !refs.status.success() || refs.stdout.is_empty() {
        return Err(invalid(
            "Create a branch or tag for the detached commit before removing the worktree.",
        ));
    }
    Ok(())
}

/// Rechecks tracked, untracked and ignored files immediately before a non-forced removal.
fn require_clean(path: &str) -> io::Result<()> {
    let status = git(
        path,
        &[
            "status",
            "--porcelain=v1",
            "--untracked-files=all",
            "--ignored=matching",
            "--ignore-submodules=none",
        ],
    )?;
    if !status.status.success() || !status.stdout.is_empty() {
        return Err(invalid(
            "Save or remove modified, untracked and ignored files before deleting the workspace.",
        ));
    }
    Ok(())
}

/// Keeps journal identifiers confined to their receipt directory.
fn parse_attempt(attempt: &str) -> io::Result<Uuid> {
    Uuid::parse_str(attempt).map_err(|_| invalid("Invalid worktree operation identity."))
}
