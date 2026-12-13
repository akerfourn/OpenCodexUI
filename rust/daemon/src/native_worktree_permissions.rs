use std::io::Write;
use std::path::Path;
use std::{fs, io};

use serde_json::{Value, json};
use uuid::Uuid;

use crate::application_wire::invalid;
use crate::native_git_worktrees::{literal_directory, native_path};
use crate::native_runtime::Connected;
use crate::native_workspace::Workspace;
use crate::source_files;
use crate::source_paths::SourcePaths;

/// Isolated permissions pinned to the physical workspace for each create or resume.
pub(crate) struct WorktreePolicy {
    id: String,
    profile: Value,
}

impl WorktreePolicy {
    /// Loads a verified profile or writes a new dedicated config for an ordinary worktree.
    pub fn prepare(
        source: &Connected<'_>,
        workspace: &Workspace,
        create: bool,
    ) -> io::Result<Option<Self>> {
        Self::prepare_inner(source, workspace, create, false)
    }

    /// Requires an isolated destination for a persisted thread selection.
    pub fn for_selection(source: &Connected<'_>, workspace: &Workspace) -> io::Result<Self> {
        Self::prepare_inner(source, workspace, true, true)?
            .ok_or_else(|| invalid("Workspace switching requires a verified destination policy."))
    }

    /// Reuses a compatible policy and optionally creates a dedicated destination.
    fn prepare_inner(
        source: &Connected<'_>,
        workspace: &Workspace,
        create: bool,
        selection: bool,
    ) -> io::Result<Option<Self>> {
        let relocated_primary =
            workspace.primary_path.is_none() && !workspace.path_aliases.is_empty();
        let isolated = workspace.primary_path.is_some() || relocated_primary || selection;
        let path = &workspace.path;
        let configuration =
            source.call("opencodex/config/read", json!({"workingDirectory":path}))?;
        let managed = configuration["config"]["default_permissions"]
            .as_str()
            .filter(|id| id.starts_with("opencodex-workspace-"));
        if !isolated && managed.is_none() {
            return Ok(None);
        }
        source_files::literal_directory(source, path)?;
        require_isolation_paths(source, path, workspace.primary_path.as_deref())?;
        let profile = isolated_profile(path);
        if let Some(id) = managed {
            let policy = Self {
                id: id.to_owned(),
                profile,
            };
            if let Err(error) = policy.verify_config(source, path) {
                if !policy.is_managed_for(&workspace.id) {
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
                let mut old = Self {
                    id: policy.id.clone(),
                    profile: policy.profile.clone(),
                };
                old.profile["workspace_roots"] = json!({ (previous):true });
                old.verify_config(source, path)?;
                if source.paths == SourcePaths::Posix {
                    source_files::replace_posix_config(
                        source,
                        path,
                        &policy.render(previous),
                        &policy.render(path),
                    )?;
                } else {
                    policy.rebind(path, previous)?;
                }
                policy.verify_config(source, path)?;
            }
            return Ok(Some(policy));
        }
        if !create && !relocated_primary {
            return Err(invalid(
                "The workspace has no verified isolated permission profile.",
            ));
        }
        require_default_policy(&configuration["config"])?;
        if let Some(primary) = &workspace.primary_path {
            let settings = source.call(
                "opencodex/config/read",
                json!({"workingDirectory": primary}),
            )?;
            if let Some(id) = settings["config"]["default_permissions"]
                .as_str()
                .filter(|id| id.starts_with("opencodex-workspace-"))
            {
                Self {
                    id: id.into(),
                    profile: isolated_profile(primary),
                }
                .verify_config(source, primary)?;
            } else {
                require_default_policy(&settings["config"])?;
            }
        }
        if !workspace
            .id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        {
            return Err(invalid(
                "Invalid workspace identity for the permission profile.",
            ));
        }
        let policy = Self {
            id: format!("opencodex-workspace-rust-{}", workspace.id),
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
            source_files::write_posix_config(source, path, &policy.render(path))?;
        } else {
            policy.write_new(path)?;
        }
        policy.verify_config(source, path)?;
        Ok(Some(policy))
    }

    /// Accepts only known identifiers; rebinding also requires the exact generated file and policy.
    fn is_managed_for(&self, workspace_id: &str) -> bool {
        self.id == format!("opencodex-workspace-rust-{workspace_id}")
            || self
                .id
                .strip_prefix("opencodex-workspace-")
                .is_some_and(|digest| {
                    digest.len() == 64
                        && digest
                            .bytes()
                            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
                })
    }

    /// Adds the exact profile and runtime root without changing Codex approval settings.
    pub fn apply(&self, params: &mut Value, path: &str) {
        params["permissions"] = json!(self.id);
        params["runtimeWorkspaceRoots"] = json!([path]);
        params["config"] = json!({ (format!("permissions.{}", self.id)): self.profile });
    }

    /// Freezes the current approvals and the independently verified destination profile.
    pub fn expectation(&self, snapshot: &Value, path: &str) -> Value {
        json!({"cwd":path,"runtimeWorkspaceRoots":[path],"activePermissionProfile":{"id":self.id,"extends":":workspace"},
            "sandbox":{"type":"workspaceWrite","writableRoots":[],"networkAccess":false,"excludeTmpdirEnvVar":true,"excludeSlashTmp":true},
            "config":{(format!("permissions.{}",self.id)):self.profile},
            "approvalPolicy":snapshot["approvalPolicy"],"approvalsReviewer":snapshot["approvalsReviewer"]})
    }

    /// Confirms Codex actually loaded the scoped profile and compatibility sandbox.
    pub fn verify(&self, response: &Value, path: &str) -> io::Result<()> {
        let sandbox = &response["sandbox"];
        if response["cwd"] != path
            || response["thread"]["cwd"] != path
            || response["thread"]["status"]["type"] != "idle"
            || response["thread"]["canAcceptDirectInput"] != true
            || response["runtimeWorkspaceRoots"] != json!([path])
            || response["activePermissionProfile"] != json!({"id":self.id,"extends":":workspace"})
            || sandbox["type"] != "workspaceWrite"
            || sandbox["writableRoots"] != json!([])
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
    fn verify_config(&self, source: &Connected<'_>, path: &str) -> io::Result<()> {
        let result = source.call(
            "opencodex/config/verifyWorkspacePermissions",
            json!({"workingDirectory":path,"profileId":self.id,"expected":self.profile}),
        )?;
        if result["matches"] != true {
            return Err(invalid(
                "Codex did not load the exact workspace profile; check project trust and overrides.",
            ));
        }
        Ok(())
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
        file.write_all(self.render(path).as_bytes())?;
        file.sync_all()
    }

    /// Rewrites only the exact file previously generated by the native backend.
    fn rebind(&self, path: &str, previous: &str) -> io::Result<()> {
        let directory = Path::new(path).join(".codex");
        literal_directory(&directory)?;
        let config = directory.join("config.toml");
        let expected = self.render(previous);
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
            file.write_all(self.render(path).as_bytes())?;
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
    fn render(&self, path: &str) -> String {
        let id = &self.id;
        let root = json!(path);
        format!(
            "# BEGIN OpenCodexUI managed default permissions\ndefault_permissions = \"{id}\"\n# END OpenCodexUI managed default permissions\n\n\
            # BEGIN OpenCodexUI managed context permissions\n[permissions.{id}]\ndescription = \"OpenCodexUI project context.\"\nextends = \":workspace\"\n\n\
            [permissions.{id}.workspace_roots]\n{root} = true\n\n[permissions.{id}.filesystem]\n\":tmpdir\" = \"read\"\n\":slash_tmp\" = \"read\"\n\n\
            [permissions.{id}.network]\nenabled = false\n# END OpenCodexUI managed context permissions\n"
        )
    }
}

/// Defines the isolated policy used for ordinary project contexts.
fn isolated_profile(path: &str) -> Value {
    json!({"description":"OpenCodexUI project context.","extends":":workspace",
        "workspace_roots": { (path):true }, "filesystem":{":tmpdir":"read",":slash_tmp":"read"},
        "network":{"enabled":false}})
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
