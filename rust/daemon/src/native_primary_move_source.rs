use std::io;
use std::path::Path;

use opencodex_files::directories::{self, Directory};
use opencodex_files::{Failure, FileResult};
use rusqlite::Connection;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::super::move_destination;
use crate::application_wire::invalid;
use crate::native_git_worktrees::lexical_absolute;
use crate::native_runtime::{Connected, Context};
use crate::native_workspace_files::exchange_with_source;
use crate::native_worktree_create_git::CreationGit;
use crate::native_worktrees::destination_for;
use crate::source_paths::SourcePaths;

/// Keeps the Git registry and the directory evidence on the same initialized source.
pub(super) struct MoveSource<'a, 'b> {
    pub client: &'a Connected<'b>,
    context: &'a Context,
}

impl<'a, 'b> MoveSource<'a, 'b> {
    /// Binds the transport to the source selected for the complete operation.
    pub fn new(context: &'a Context, client: &'a Connected<'b>) -> Self {
        Self { client, context }
    }

    /// Uses the existing Git runner in the checkout's source filesystem.
    pub fn git(&self) -> CreationGit<'_, 'b> {
        CreationGit((self.client.paths != SourcePaths::Host).then_some(self.client))
    }

    /// Resolves an absent destination in its source, including configured storage roots.
    pub fn destination(
        &self,
        request: &Value,
        project: &str,
        workspace: &str,
        from: &str,
    ) -> io::Result<(String, Option<String>)> {
        let source = &self.client.source_id;
        if self.client.paths == SourcePaths::Host {
            let (path, root) =
                move_destination(self.context, request, project, source, workspace, from)?;
            if !self.missing(&path)? {
                return Err(invalid("The destination directory already exists."));
            }
            return Ok((path, root));
        }
        let (path, root) = destination_for(
            self.context,
            request,
            project,
            source,
            workspace,
            self.client.paths,
        )?;
        if overlaps(self.client.paths, from, &path)? {
            return Err(invalid(
                "Move destination must be separate from the current checkout.",
            ));
        }
        self.git()
            .remote_destination(from, &path, root.as_deref(), project)?;
        Ok((path, root))
    }

    /// Reads the directory and its Git marker without interpreting remote paths on the host.
    pub fn inspect(&self, path: &str) -> io::Result<Directory> {
        match self.client.paths {
            SourcePaths::Host => directories::inspect(Path::new(path)),
            SourcePaths::Posix | SourcePaths::Custom => self.observe("inspect", path),
        }
    }

    /// Verifies an administrative directory independently of the Git links.
    pub fn identity(&self, path: &str) -> io::Result<String> {
        match self.client.paths {
            SourcePaths::Host => directories::identity(Path::new(path)),
            SourcePaths::Posix | SourcePaths::Custom => self.observe("identity", path),
        }
    }

    /// Requires positive proof of absence on the owning filesystem.
    pub fn missing(&self, path: &str) -> io::Result<bool> {
        match self.client.paths {
            SourcePaths::Host => directories::missing(Path::new(path)),
            SourcePaths::Posix | SourcePaths::Custom => self.observe("missing", path),
        }
    }

    /// Distinguishes a refused rename from a lost source reply.
    pub fn rename(
        &self,
        db: &Connection,
        path: &str,
        destination: &str,
        identity: &str,
    ) -> FileResult<FileResult<()>> {
        if self.client.paths == SourcePaths::Host {
            return Ok(
                directories::rename(Path::new(path), Path::new(destination), identity)
                    .map_err(Failure::from),
            );
        }
        let request = json!({"type":"primaryDirectory","operation":"rename","path":path,
            "destinationPath":destination,"identity":identity});
        let result = exchange_with_source(
            &self.context.source_file_helpers,
            self.client,
            request,
            Vec::new(),
            || self.client.verify_current(db).map_err(Failure::from),
        )?;
        match result {
            Ok(Value::Null) => Ok(Ok(())),
            Ok(_) => Err(Failure::new(
                "unavailable",
                "Invalid directory rename acknowledgement.",
            )),
            Err(error) => Ok(Err(error)),
        }
    }

    /// Parses a verified helper reply without accepting an incomplete observation.
    fn observe<T: DeserializeOwned>(&self, operation: &str, path: &str) -> io::Result<T> {
        self.client.paths.validate(path)?;
        let reply = exchange_with_source(
            &self.context.source_file_helpers,
            self.client,
            json!({"type":"primaryDirectory","operation":operation,"path":path}),
            Vec::new(),
            || Ok(()),
        )
        .and_then(|observation| observation)
        .map_err(|error| io::Error::other(error.details))?;
        serde_json::from_value(reply).map_err(io::Error::other)
    }
}

/// Translates an interior path and preserves separate checkouts using source path semantics.
pub(super) fn moved_path(
    paths: SourcePaths,
    path: &str,
    from: &str,
    to: &str,
) -> io::Result<String> {
    if paths.same(path, from)? {
        return Ok(to.to_owned());
    }
    if !paths.contains(from, path)? {
        return Ok(path.to_owned());
    }
    match paths {
        SourcePaths::Host => {
            let relative: std::path::PathBuf = Path::new(path)
                .components()
                .skip(Path::new(from).components().count())
                .collect();
            lexical_absolute(&Path::new(to).join(relative))
        }
        SourcePaths::Posix | SourcePaths::Custom => {
            let separator = if paths.is_windows(path) { '\\' } else { '/' };
            let path = paths.normalize(path)?;
            let from = paths.normalize(from)?;
            let depth = from.trim_end_matches(separator).split(separator).count();
            let relative = path
                .split(separator)
                .skip(depth)
                .collect::<Vec<_>>()
                .join("/");
            Ok(paths.join(to, &relative))
        }
    }
}

/// Rejects equal or nested locations in either direction.
pub(super) fn overlaps(paths: SourcePaths, left: &str, right: &str) -> io::Result<bool> {
    Ok(paths.contains(left, right)? || paths.contains(right, left)?)
}
