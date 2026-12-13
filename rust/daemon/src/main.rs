use std::io::{self, BufRead, Write};
use std::time::Duration;

mod application;
mod application_catalog;
mod application_codex;
mod application_host;
mod application_wire;
mod application_worker;
mod approval_wire;
mod cache_profile;
mod cache_queue;
mod chat_wire;
mod child_process;
mod codex_session;
mod codex_stdio;
mod emoji_catalog;
mod json_file;
mod managed_codex;
mod model_catalog;
mod native_chat;
mod native_chat_catalog;
mod native_chat_edit;
mod native_chat_history;
mod native_chat_input;
mod native_chat_mapping;
mod native_command_runs;
mod native_compose;
mod native_desktop_reads;
mod native_directory;
mod native_git_operations;
mod native_git_worktrees;
mod native_profile;
mod native_projects;
mod native_runtime;
mod native_sessions;
mod native_source_catalog;
mod native_source_sync;
mod native_tool_context;
mod native_tools;
mod native_workspace;
mod native_workspace_switch;
mod native_workspace_text;
mod native_worktree_activity;
mod native_worktree_create_git;
mod native_worktree_discovery;
mod native_worktree_lifecycle;
mod native_worktree_permissions;
mod native_worktrees;
mod profile_settings;
mod project_groups;
mod project_preferences;
mod project_search;
mod project_tasks;
mod source_files;
mod source_launch;
mod source_paths;
mod source_wire;
mod thread_catalog;
mod workspace_permissions;

/// Serves the private launcher's health check until the parent closes its input.
fn serve(input: impl BufRead, mut output: impl Write) -> io::Result<()> {
    for line in input.lines() {
        if line? != "ping" {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "expected ping"));
        }

        output.write_all(b"pong\n")?;
        output.flush()?;
    }

    Ok(())
}

/// Selects the desktop backend, a Codex connection, or the installer health check.
fn main() -> io::Result<()> {
    let mut args = std::env::args_os().skip(1);
    let Some(mode) = args.next() else {
        return serve(io::stdin().lock(), io::stdout().lock());
    };
    if mode == "--app-stdio" {
        return application::serve(args);
    }
    if mode != "--codex-stdio" {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Unknown daemon mode.",
        ));
    }

    let timeout_ms = args
        .next()
        .and_then(|value| value.to_str().and_then(|value| value.parse::<u64>().ok()))
        .filter(|milliseconds| *milliseconds > 0)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "Expected a positive Codex request timeout in milliseconds.",
            )
        })?;
    let executable = args.next().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "Expected a Codex executable.")
    })?;
    if let Some(status) = codex_stdio::relay(executable, args, Duration::from_millis(timeout_ms))?
        && !status.success()
    {
        std::process::exit(status.code().unwrap_or(1));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_serve_should_reply_to_each_ping_and_exit_at_eof() {
        let mut output = Vec::new();

        serve(&b"ping\nping\r\n"[..], &mut output).unwrap();

        assert_eq!(output, b"pong\npong\n");
    }

    #[test]
    fn test_serve_should_reject_an_unknown_request() {
        let mut output = Vec::new();

        let error = serve(&b"unknown\n"[..], &mut output).unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(error.to_string(), "expected ping");
        assert!(output.is_empty());
    }
}
