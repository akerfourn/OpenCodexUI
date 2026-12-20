use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::{fs, io};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::{Value, json};

use crate::application_catalog::Source;
use crate::application_wire::invalid;
use crate::json_file::JsonFile;
use crate::native_git_worktrees::{literal_directory, literal_file};
use crate::native_profile::write_connection;
use crate::native_runtime::{Context, required};
use crate::native_worktree_activity::{git_guard, source_guard};
use crate::project_rules::Rule;
use crate::{native_workspace, project_rule_format, project_rules, source_launch};

const FILE_NAME: &str = "opencodex-ui.rules";

/// Keeps restart status with the source instance owned by this daemon.
#[derive(Default)]
pub(crate) struct RuleRuntime {
    sources: Mutex<BTreeMap<String, RuntimeState>>,
}

enum RuntimeState {
    Pending,
    Restarting,
    Error(String),
}

impl RuleRuntime {
    /// Projects the current transition without keeping the lock across I/O.
    fn snapshot(&self, source: Option<&Source>) -> (&'static str, Option<String>) {
        let states = self
            .sources
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        match source.and_then(|source| states.get(&source.id)) {
            Some(RuntimeState::Pending) => (
                "restartPending",
                Some("Project command rules changed. Restart Codex to apply them.".into()),
            ),
            Some(RuntimeState::Restarting) => (
                "restarting",
                Some("Codex is restarting to apply project command rules.".into()),
            ),
            Some(RuntimeState::Error(message)) => ("error", Some(message.clone())),
            None => ("ready", None),
        }
    }

    /// Retains only pending changes or ongoing and failed restarts.
    pub fn set_ready(&self, source: &str) {
        self.set(source, None);
    }

    /// Updates the transition reported in subsequent snapshots.
    fn set(&self, source: &str, state: Option<RuntimeState>) {
        let mut states = self
            .sources
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(state) = state {
            states.insert(source.into(), state);
        } else {
            states.remove(source);
        }
    }
}

struct Target {
    project: String,
    checkout: String,
    source: Option<Source>,
}

impl Target {
    /// Resolves the selected project or worktree from persisted identities.
    fn read(context: &Context, database: &Connection, request: &Value) -> io::Result<Self> {
        let project = required(request, "projectId")?;
        let entry = database
            .query_row(
                "SELECT path,source_id FROM projects WHERE id=?1",
                [project],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)),
            )
            .optional()
            .map_err(io::Error::other)?
            .ok_or_else(|| invalid("Project not found."))?;
        let (mut checkout, owner) = entry;
        if !request["workspaceId"].is_null() {
            let workspace =
                native_workspace::snapshot(database, required(request, "workspaceId")?)?;
            if workspace["projectId"] != project
                || workspace["sourceId"].as_str() != owner.as_deref()
                || !workspace["removedAt"].is_null()
                || workspace["movePending"] == true
                || workspace["removalPending"] == true
            {
                return Err(invalid(
                    "The workspace no longer belongs to this project or is undergoing maintenance.",
                ));
            }
            checkout = required(&workspace, "path")?.to_owned();
        }
        let source = owner
            .as_deref()
            .map(|owner| Source::select(&context.cache, Some(owner), &context.settings))
            .transpose()?;
        Ok(Self {
            project: project.into(),
            checkout,
            source,
        })
    }

    /// Matches the legacy command rule support for filesystem-accessible sources.
    fn local_source(&self) -> Option<&Source> {
        self.source
            .as_ref()
            .filter(|source| source.has_local_access())
    }

    /// Keeps the exact legacy file location and state keys.
    fn file(&self) -> PathBuf {
        Path::new(&self.checkout)
            .join(".codex")
            .join("rules")
            .join(FILE_NAME)
    }

    /// Rejects effects on a checkout moved or reassigned after the request started.
    fn verify(&self, context: &Context, database: &Connection, request: &Value) -> io::Result<()> {
        let current = Self::read(context, database, request)?;
        if self.checkout != current.checkout
            || self.source.as_ref().map(|source| &source.id)
                != current.source.as_ref().map(|source| &source.id)
        {
            return Err(invalid(
                "The project rule checkout changed. Refresh its settings.",
            ));
        }
        if let Some(source) = &self.source {
            source.verify_current(database)?;
        }
        Ok(())
    }

    /// Publishes an updated snapshot only for the affected checkout.
    fn publish(&self, context: &Context, snapshot: &Value) -> io::Result<()> {
        context.emit(
            json!({"type":"projectRules.updated","projectId":self.project,
            "workspacePath":self.checkout,"snapshot":snapshot}),
        )
    }
}

struct Snapshot {
    rules: Vec<Rule>,
    generated: Option<Option<String>>,
    desired: String,
    current: Option<Vec<u8>>,
}

impl Snapshot {
    /// Reads the ordered draft, the last published hash, and the actual managed file.
    fn read(database: &Connection, target: &Target) -> io::Result<Self> {
        let rules = project_rules::list(database, &target.project).map_err(io::Error::other)?;
        let desired = project_rule_format::render(&rules);
        let path = target.file();
        let generated = database
            .query_row(
                "SELECT generated_hash FROM project_command_rule_file_states
             WHERE project_id=?1 AND generated_path=?2",
                params![target.project, path.to_str()],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()
            .map_err(io::Error::other)?;
        let current = if target.local_source().is_some() {
            read_file(&path)?
        } else {
            None
        };
        Ok(Self {
            rules,
            generated,
            desired,
            current,
        })
    }

    /// Projects the cache and disk state alongside the source's restart status.
    fn wire(&self, context: &Context, target: &Target) -> Value {
        let supported = target.local_source().is_some();
        let file_path = supported.then(|| target.file());
        let current = self.current_hash();
        let desired = project_rule_format::hash(&self.desired);
        let generated = self.generated.as_ref().and_then(Option::as_ref);
        let file_status = if !supported {
            "unsupported"
        } else {
            match current.as_ref() {
                Some(current) if *current == desired => "synchronized",
                Some(current)
                    if self.generated.is_none()
                        || generated.is_some_and(|previous| previous != current) =>
                {
                    "external"
                }
                None if generated.is_none() => "notGenerated",
                _ => "pending",
            }
        };
        let (state, message) = context.project_rules.snapshot(target.local_source());
        json!({"rules":self.rules,"status":{
            "projectId":target.project,"sourceId":target.source.as_ref().map(|source| &source.id),
            "filePath":file_path,"fileStatus":file_status,"generatedHash":generated,
            "currentHash":current,"desiredHash":desired,"isSupported":supported,
            "runtimeState":state,"runtimeMessage":message
        }})
    }

    /// Uses the legacy string digest for compatibility with existing rule file states.
    fn current_hash(&self) -> Option<String> {
        self.current
            .as_deref()
            .map(|bytes| project_rule_format::hash(&String::from_utf8_lossy(bytes)))
    }
}

/// Dispatches the project rule operations that inspect or affect a source.
pub(crate) fn execute(context: &Context, request: &Value, method: &str) -> io::Result<Value> {
    let mut database = write_connection(&context.cache)?;
    let target = Target::read(context, &database, request)?;
    match method {
        "projectRules.list" => Ok(Snapshot::read(&database, &target)?.wire(context, &target)),
        "projectRules.apply" => apply(context, &mut database, request, &target),
        "projectRules.test" => test(context, &database, request, &target),
        "projectRules.restart" => restart(context, &database, request, &target),
        _ => unreachable!("checked project rule route"),
    }
}

/// Publishes a draft after reviewing external changes and verifying the checkout under a writer lock.
fn apply(
    context: &Context,
    database: &mut Connection,
    request: &Value,
    target: &Target,
) -> io::Result<Value> {
    let Some(source) = target.local_source() else {
        let snapshot = Snapshot::read(database, target)?.wire(context, target);
        return Ok(json!({"applied":false,"requiresConfirmation":false,"snapshot":snapshot}));
    };
    let file = target.file();
    let _source_guard = source_guard(context, &source.id, false)?;
    let _rule_guard = git_guard(context, &source.id, &file.to_string_lossy())?;
    let transaction = database
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(io::Error::other)?;
    target.verify(context, &transaction, request)?;
    let before = Snapshot::read(&transaction, target)?;
    let snapshot = before.wire(context, target);
    if snapshot["status"]["fileStatus"] == "external" && request["force"] != true {
        return Ok(json!({"applied":false,"requiresConfirmation":true,"snapshot":snapshot}));
    }
    let hash = project_rule_format::hash(&before.desired);
    transaction.execute(
        "INSERT INTO project_command_rule_file_states(project_id,generated_hash,generated_path,updated_at)
         VALUES(?1,?2,?3,strftime('%Y-%m-%dT%H:%M:%fZ','now')) ON CONFLICT DO UPDATE SET
         generated_hash=excluded.generated_hash,generated_path=excluded.generated_path,updated_at=excluded.updated_at",
        params![target.project, hash, file.to_str()],
    ).map_err(io::Error::other)?;
    write_file(target, &file, &before)?;
    transaction.commit().map_err(io::Error::other)?;
    context
        .project_rules
        .set(&source.id, Some(RuntimeState::Pending));
    let snapshot = Snapshot::read(database, target)?.wire(context, target);
    target.publish(context, &snapshot)?;
    Ok(json!({"applied":true,"requiresConfirmation":false,"snapshot":snapshot}))
}

/// Evaluates argv with Codex's policy checker using the managed file in the owned checkout.
fn test(
    context: &Context,
    database: &Connection,
    request: &Value,
    target: &Target,
) -> io::Result<Value> {
    let command = project_rule_format::tokenize(required(request, "command")?)?;
    let source = target
        .local_source()
        .ok_or_else(|| invalid("Project command rule testing is unavailable for this source."))?;
    let _source_guard = source_guard(context, &source.id, false)?;
    target.verify(context, database, request)?;
    let file = target.file();
    let _rule_guard = git_guard(context, &source.id, &file.to_string_lossy())?;
    let snapshot = Snapshot::read(database, target)?.wire(context, target);
    if snapshot["status"]["fileStatus"] != "synchronized" {
        return Err(invalid("Apply the project rules before testing a command."));
    }
    let client = context.connect(Some(&source.id), false, false, false)?;
    client.verify_current(database)?;
    let launcher = source_launch::Launch::host_cli(source, &context.settings)?;
    let executable = launcher
        .executable
        .to_str()
        .ok_or_else(|| invalid("Expected a UTF-8 Codex path."))?;
    let file = file
        .to_str()
        .ok_or_else(|| invalid("Expected a UTF-8 rule file path."))?;
    let mut argv = vec![executable];
    for argument in &launcher.args {
        argv.push(
            argument
                .to_str()
                .ok_or_else(|| invalid("Expected a UTF-8 Codex argument."))?,
        );
    }
    argv.extend(["execpolicy", "check", "--pretty", "--rules", file, "--"]);
    argv.extend(command.iter().map(String::as_str));
    let reply = client.call("opencodex/command/exec", json!({
        "argv":argv,"workingDirectory":target.checkout,"timeoutMs":30_000,"outputBytesCap":1048576
    }))?;
    Ok(project_rule_format::result(command, &reply))
}

/// Restarts the selected source through the relay's busy checks.
fn restart(
    context: &Context,
    database: &Connection,
    request: &Value,
    target: &Target,
) -> io::Result<Value> {
    let source = target
        .local_source()
        .ok_or_else(|| invalid("Project rule restart is unavailable for this source."))?;
    let _source_guard = source_guard(context, &source.id, true)?;
    target.verify(context, database, request)?;
    let before = Snapshot::read(database, target)?;
    if before.wire(context, target)["status"]["fileStatus"] != "synchronized" {
        return Err(invalid("Apply the project rules before restarting Codex."));
    }
    context
        .project_rules
        .set(&source.id, Some(RuntimeState::Restarting));
    target.publish(context, &before.wire(context, target))?;
    let restart = context.connect(Some(&source.id), true, true, false);
    if let Err(error) = restart {
        context
            .project_rules
            .set(&source.id, Some(RuntimeState::Error(error.to_string())));
        target.publish(context, &before.wire(context, target))?;
        return Err(error);
    }
    context.project_rules.set_ready(&source.id);
    let snapshot = Snapshot::read(database, target)?.wire(context, target);
    target.publish(context, &snapshot)?;
    Ok(snapshot)
}

/// Reads only a literal managed file and distinguishes missing directories from inaccessible ones.
fn read_file(path: &Path) -> io::Result<Option<Vec<u8>>> {
    let parent = path.parent().expect("project rule file parent");
    match literal_directory(parent).and_then(|()| literal_file(path)) {
        Ok(true) => fs::read(path).map(Some),
        Ok(false) => Err(invalid(
            "The project command rule file is not a literal file.",
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Atomically publishes the generated file only if the reviewed disk contents still match.
fn write_file(target: &Target, file: &Path, snapshot: &Snapshot) -> io::Result<()> {
    let mut directory = PathBuf::from(&target.checkout);
    literal_directory(&directory)?;
    for segment in [".codex", "rules"] {
        directory.push(segment);
        match fs::create_dir(&directory) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        literal_directory(&directory)?;
    }
    JsonFile::new(&directory, FILE_NAME).write_text_checked(
        &snapshot.desired,
        snapshot.current.is_some(),
        || {
            if read_file(file)? != snapshot.current {
                return Err(invalid(
                    "The project command rule file changed while applying the draft.",
                ));
            }
            Ok(())
        },
    )
}
