use std::io::Write;
use std::path::Path;
use std::{fs, io};

use serde_json::{Value, json};
use uuid::Uuid;

use crate::application_wire::invalid;
use crate::native_git_worktrees::{literal_directory, native_path};
use crate::native_runtime::Connected;
use crate::native_workspace::Workspace;
use crate::project_context_config::{self, Profile};
use crate::source_files;
use crate::source_paths::SourcePaths;

/// Isolated permissions pinned to the physical workspace for each create or resume.
pub(crate) struct WorktreePolicy {
    id: String,
    profile: Profile,
}

impl WorktreePolicy {
    /// Loads a verified profile or writes a new dedicated config for an ordinary worktree.
    pub fn prepare(
        source: &Connected<'_>,
        workspace: &Workspace,
        create: bool,
    ) -> io::Result<Option<Self>> {
        Self::prepare_inner(source, workspace, create, None)
    }

    /// Requires an isolated destination for a persisted thread selection.
    pub fn for_selection(
        source: &Connected<'_>,
        workspace: &Workspace,
        from: &str,
    ) -> io::Result<Self> {
        Self::prepare_inner(source, workspace, true, Some(from))?
            .ok_or_else(|| invalid("Workspace switching requires a verified destination policy."))
    }

    /// Reuses a compatible policy and optionally creates a dedicated destination.
    fn prepare_inner(
        source: &Connected<'_>,
        workspace: &Workspace,
        create: bool,
        from: Option<&str>,
    ) -> io::Result<Option<Self>> {
        let relocated_primary =
            workspace.primary_path.is_none() && !workspace.path_aliases.is_empty();
        let isolated = workspace.primary_path.is_some() || relocated_primary || from.is_some();
        let path = &workspace.path;
        let configuration =
            source.call("opencodex/config/read", json!({"workingDirectory":path}))?;
        let managed = configuration["config"]["default_permissions"]
            .as_str()
            .filter(|id| id.starts_with("opencodex-workspace-"));
        if !isolated && managed.is_none() {
            if project_context_config::has_constraints(&workspace.context) {
                verify_primary(source, &workspace.context, path)?;
            }
            return Ok(None);
        }
        let profile = isolated_profile(source, workspace, from)?;
        if let Some(id) = managed {
            let policy = Self {
                id: id.to_owned(),
                profile,
            };
            if let Err(error) = policy.verify_config(source, path, path) {
                if !is_managed_for(&policy.id, &workspace.id) {
                    return Err(error);
                }
                let previous =
                    configuration["config"]["permissions"][&policy.id]["workspace_roots"]
                        .as_object()
                        .and_then(|roots| {
                            roots
                                .keys()
                                .find(|root| workspace.path_aliases.contains(root))
                        });
                let Some(previous) = previous else {
                    return Err(error);
                };
                policy.verify_config(source, path, previous)?;
                if source.paths == SourcePaths::Posix {
                    source_files::replace_posix_config(
                        source,
                        path,
                        &policy.render(previous)?,
                        &policy.render(path)?,
                    )?;
                } else {
                    policy.rebind(path, previous)?;
                }
                policy.verify_config(source, path, path)?;
            }
            return Ok(Some(policy));
        }
        if !create && !relocated_primary {
            return Err(invalid(
                "The workspace has no verified isolated permission profile.",
            ));
        }
        require_default_or_context(source, &configuration["config"], &workspace.context, path)?;
        if let Some(primary) = &workspace.primary_path {
            let settings = source.call(
                "opencodex/config/read",
                json!({"workingDirectory": primary}),
            )?;
            if let Some(id) = settings["config"]["default_permissions"]
                .as_str()
                .filter(|id| id.starts_with("opencodex-workspace-"))
            {
                let profile = Profile::from_preferences(
                    source.paths,
                    primary,
                    &workspace.context,
                    true,
                    &[path],
                )?;
                verify_config(source, id, primary, &profile.value(primary))?;
            } else {
                require_default_or_context(
                    source,
                    &settings["config"],
                    &workspace.context,
                    primary,
                )?;
            }
        }
        let policy = Self {
            id: workspace_profile_id(&workspace.id)?,
            profile,
        };
        if source.paths == SourcePaths::Posix {
            if !source
                .paths
                .trusted(&configuration["config"]["projects"], path)
            {
                return Err(invalid(
                    "Trust the remote worktree in Codex before creating its isolated profile.",
                ));
            }
            source_files::write_posix_config(source, path, &policy.render(path)?)?;
        } else {
            policy.write_new(path)?;
        }
        policy.verify_config(source, path, path)?;
        Ok(Some(policy))
    }

    /// Adds the exact profile and runtime root without changing Codex approval settings.
    pub fn apply(&self, params: &mut Value, path: &str) {
        params["permissions"] = json!(self.id);
        params["runtimeWorkspaceRoots"] = json!([path]);
        params["config"] =
            json!({ (format!("permissions.{}", self.id)): self.profile.value(path) });
    }

    /// Freezes the current approvals and the independently verified destination profile.
    pub fn expectation(&self, snapshot: &Value, path: &str) -> Value {
        json!({"cwd":path,"runtimeWorkspaceRoots":[path],"activePermissionProfile":{"id":self.id,"extends":":workspace"},
            "sandbox":{"type":"workspaceWrite","writableRoots":self.profile.writable,"networkAccess":false,"excludeTmpdirEnvVar":true,"excludeSlashTmp":true},
            "config":{(format!("permissions.{}",self.id)):self.profile.value(path)},
            "approvalPolicy":snapshot["approvalPolicy"],"approvalsReviewer":snapshot["approvalsReviewer"]})
    }

    /// Confirms Codex actually loaded the scoped profile and compatibility sandbox.
    pub fn verify(&self, response: &Value, path: &str, previous: Option<&str>) -> io::Result<()> {
        let sandbox = &response["sandbox"];
        if response["cwd"] != path
            || !matches_thread_location(&response["thread"], path, previous)
            || response["thread"]["status"]["type"] != "idle"
            || response["thread"]["canAcceptDirectInput"] != true
            || response["runtimeWorkspaceRoots"] != json!([path])
            || response["activePermissionProfile"] != json!({"id":self.id,"extends":":workspace"})
            || sandbox["type"] != "workspaceWrite"
            || sandbox["writableRoots"] != json!(self.profile.writable)
            || sandbox["networkAccess"] != false
            || sandbox["excludeTmpdirEnvVar"] != true
            || sandbox["excludeSlashTmp"] != true
        {
            return Err(invalid(
                "Codex did not confirm the requested isolated workspace policy.",
            ));
        }
        Ok(())
    }

    /// Reuses the same complete effective-config check as the compatibility backend.
    fn verify_config(&self, source: &Connected<'_>, path: &str, root: &str) -> io::Result<()> {
        verify_config(source, &self.id, path, &self.profile.value(root))
    }

    /// Writes a new managed config without replacing user-owned content.
    fn write_new(&self, path: &str) -> io::Result<()> {
        let directory = Path::new(path).join(".codex");
        match fs::create_dir(&directory) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        literal_directory(&directory)?;
        let mut file = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(directory.join("config.toml"))?;
        file.write_all(self.render(path)?.as_bytes())?;
        file.sync_all()
    }

    /// Rewrites only the exact file previously generated by the native backend.
    fn rebind(&self, path: &str, previous: &str) -> io::Result<()> {
        let directory = Path::new(path).join(".codex");
        literal_directory(&directory)?;
        let config = directory.join("config.toml");
        let expected = self.render(previous)?;
        let matches_previous = || -> io::Result<bool> {
            Ok(crate::native_git_worktrees::literal_file(&config)?
                && fs::read_to_string(&config)? == expected)
        };
        if !matches_previous()? {
            return Err(invalid(
                "The workspace configuration contains user changes.",
            ));
        }
        let temporary = directory.join(format!(".opencodex-{}.tmp", Uuid::new_v4()));
        let result = (|| {
            let mut file = fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&temporary)?;
            file.write_all(self.render(path)?.as_bytes())?;
            file.sync_all()?;
            drop(file);
            if !matches_previous()? {
                return Err(invalid(
                    "The workspace configuration changed during rebinding.",
                ));
            }
            fs::rename(&temporary, &config)
        })();
        if result.is_err() {
            let _ = fs::remove_file(temporary);
        }
        result
    }

    /// Produces the exact managed file used when checking ownership on relocation.
    fn render(&self, path: &str) -> io::Result<String> {
        self.profile.replace("", &self.id, path)
    }
}

/// Accepts the historical or case-normalized index CWD of a journaled relocation.
pub(crate) fn matches_thread_location(thread: &Value, path: &str, previous: Option<&str>) -> bool {
    let cwd = thread["cwd"].as_str();
    cwd == Some(path)
        || previous.is_some_and(|previous| {
            cwd == Some(previous)
                || cwd
                    .is_some_and(|cwd| cwd == previous.to_lowercase() || cwd == path.to_lowercase())
        })
}

/// Builds the managed isolated policy from the worktree's saved project context.
pub(crate) fn isolated_profile(
    source: &Connected<'_>,
    workspace: &Workspace,
    from: Option<&str>,
) -> io::Result<Profile> {
    source_files::literal_directory(source, &workspace.path)?;
    require_isolation_paths(source, &workspace.path, workspace.primary_path.as_deref())?;
    let excluded: Vec<_> = workspace
        .primary_path
        .as_deref()
        .into_iter()
        .chain(workspace.path_aliases.iter().map(String::as_str))
        .chain(from)
        .collect();
    let mut context = workspace.context.clone();
    for folder in context["folders"]
        .as_array_mut()
        .into_iter()
        .flatten()
        .filter(|folder| folder["enabled"] == true)
    {
        let path = folder["path"]
            .as_str()
            .ok_or_else(|| invalid("Expected an absolute context folder."))?;
        source_files::literal_directory(source, path)?;
        if source.paths == SourcePaths::Host {
            folder["path"] = json!(native_path(Path::new(path))?);
        }
    }
    if source.paths == SourcePaths::Host {
        let root = native_path(Path::new(&workspace.path))?;
        let canonical = excluded
            .iter()
            .map(|path| match native_path(Path::new(path)) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok((*path).to_owned()),
                result => result,
            })
            .collect::<io::Result<Vec<_>>>()?;
        let excluded = canonical.iter().map(String::as_str).collect::<Vec<_>>();
        return Profile::from_preferences(source.paths, &root, &context, true, &excluded);
    }
    Profile::from_preferences(source.paths, &workspace.path, &context, true, &excluded)
}

/// Names a native isolated policy with a stable workspace identity.
pub(crate) fn workspace_profile_id(workspace: &str) -> io::Result<String> {
    if workspace.is_empty()
        || !workspace
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    {
        return Err(invalid(
            "Invalid workspace identity for the permission profile.",
        ));
    }
    Ok(format!("opencodex-workspace-rust-{workspace}"))
}

/// Recognizes the IDs written by native and compatibility workspace preparation.
pub(crate) fn is_managed_for(id: &str, workspace: &str) -> bool {
    id == format!("opencodex-workspace-rust-{workspace}")
        || id
            .strip_prefix("opencodex-workspace-")
            .is_some_and(|digest| {
                digest.len() == 64
                    && digest
                        .bytes()
                        .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
            })
}

/// Keeps Codex's effective primary permissions tied to the saved context.
fn verify_primary(source: &Connected<'_>, context: &Value, path: &str) -> io::Result<()> {
    let id = project_context_config::profile_id(context);
    let profile = Profile::from_preferences(source.paths, path, context, false, &[])?;
    verify_config(source, id, path, &profile.value(path))
}

/// Accepts the same built-in defaults and the project's synchronized permission profile.
fn require_default_or_context(
    source: &Connected<'_>,
    config: &Value,
    context: &Value,
    path: &str,
) -> io::Result<()> {
    if config["default_permissions"] == project_context_config::profile_id(context) {
        return verify_primary(source, context, path);
    }
    require_default_policy(config)
}

/// Confirms the source selected the requested profile and loaded its whole policy.
fn verify_config(source: &Connected<'_>, id: &str, path: &str, profile: &Value) -> io::Result<()> {
    let result = source.call(
        "opencodex/config/verifyWorkspacePermissions",
        json!({"workingDirectory":path,"profileId":id,"expected":profile}),
    )?;
    if result["matches"] != true {
        return Err(invalid(
            "Codex did not load the exact workspace profile; check project trust and overrides.",
        ));
    }
    Ok(())
}

/// Requires plain policy paths and prevents a secondary from broadening its primary's scope.
fn require_isolation_paths(
    source: &Connected<'_>,
    path: &str,
    primary: Option<&str>,
) -> io::Result<()> {
    if path.contains(['\n', '\r', '\0', '*', '?', '[', ']', '{', '}']) {
        return Err(invalid(
            "Isolated workspace permissions require a literal path.",
        ));
    }
    if let Some(primary) = primary {
        source_files::literal_directory(source, primary)?;
        let (path, primary) = if source.paths == SourcePaths::Host {
            (
                native_path(Path::new(path))?,
                native_path(Path::new(primary))?,
            )
        } else {
            (path.to_owned(), primary.to_owned())
        };
        if source.paths.contains(&path, &primary)? || source.paths.contains(&primary, &path)? {
            return Err(invalid(
                "Isolated workspace permissions require separate literal directories.",
            ));
        }
    }
    Ok(())
}

/// Refuses implicit replacements of a configured custom or restricted default policy.
fn require_default_policy(config: &Value) -> io::Result<()> {
    if config["default_permissions"]
        .as_str()
        .is_some_and(|id| id != ":workspace")
        || (config["default_permissions"].is_null()
            && config["sandbox_mode"]
                .as_str()
                .is_some_and(|mode| mode != "workspace-write"))
    {
        return Err(invalid(
            "The native workspace cannot replace the existing source policy.",
        ));
    }
    Ok(())
}
