use std::borrow::Cow;
use std::fs;
use std::io;
use std::path::Path;

use serde_json::{Value, json};

use crate::application_wire::invalid;
use crate::json_file::JsonFile;
use crate::native_git_operations::connected_git;
use crate::native_runtime::{Context, required};
use crate::native_tool_context::checkout;
use crate::native_worktree_activity::{git_guard, source_guard};

const USER_PROMPT: &str = "prompt-commit.user.md";
const DEFAULT_PROMPT: &str = include_str!("../../../prompt-commit.default.md");
const GENERATION_PROMPT: &str = include_str!("../../../prompt-commit.generation.md");

/// Recognizes the editable profile prompt and the one-shot generator in standalone mode.
pub(crate) fn supports(method: &str) -> bool {
    matches!(
        method,
        "commitPrompt.get"
            | "commitPrompt.update"
            | "commitPrompt.reset"
            | "git.commitMessage.generate"
    )
}

/// Keeps the existing prompt format and response contracts for the desktop.
pub(crate) fn execute(context: &Context, request: &Value, method: &str) -> io::Result<Value> {
    let default = resource(context, "defaultCommitPromptPath", DEFAULT_PROMPT)?;
    let update = match method {
        "commitPrompt.get" | "git.commitMessage.generate" => None,
        "commitPrompt.update" => Some(
            request["prompt"]
                .as_str()
                .ok_or_else(|| invalid("Expected an editable commit prompt."))?,
        ),
        "commitPrompt.reset" => Some(default.as_ref()),
        _ => return Err(invalid("Unsupported commit message operation.")),
    };
    let user = read_or_update(context, update, &default)?;
    if method == "git.commitMessage.generate" {
        let prompt = if user.trim().is_empty() {
            default.as_ref()
        } else {
            &user
        };
        return generate(context, request, prompt);
    }
    Ok(json!({
        "isDefault":user == default,
        "prompt":user,"defaultPrompt":default
    }))
}

/// Reads or updates the same Markdown used by older backends through an atomic replacement.
fn read_or_update(context: &Context, update: Option<&str>, default: &str) -> io::Result<String> {
    let directory = Path::new(required(&context.options, "userDataPath")?);
    let document = JsonFile::new(directory, USER_PROMPT);
    let lock = document.open_lock()?;
    lock.lock()?;
    if let Some(update) = update {
        document.write_text(update)?;
        return Ok(update.to_owned());
    }
    match fs::read_to_string(directory.join(USER_PROMPT)) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            document.write_text(default)?;
            Ok(default.to_owned())
        }
        saved => saved,
    }
}

/// Captures staged metadata from the owning Git source and uses one ephemeral Codex turn.
fn generate(context: &Context, request: &Value, prompt: &str) -> io::Result<Value> {
    let (path, owner) = checkout(context, request)?;
    let _source_guard = source_guard(context, &owner.id, false)?;
    let git = connected_git(context, request, path, &owner)?;
    let (stat, status, numbers) = {
        let _git_guard = git_guard(context, &owner.id, &git.path)?;
        (
            git.checked(&["diff", "--cached", "--stat"])?.stdout,
            git.checked(&["diff", "--cached", "--name-status"])?.stdout,
            git.checked(&["diff", "--cached", "--numstat"])?.stdout,
        )
    };
    let template = resource(context, "generationCommitPromptPath", GENERATION_PROMPT)?;
    let language = if request["language"] == "fr" {
        "French"
    } else {
        "English"
    };
    let instruction = request["instruction"].as_str().unwrap_or_default().trim();
    let final_prompt = template
        .replace("##LANG##", language)
        .replace("##EXTRA_PROMPT##", instruction)
        .replace("##STAGED_STAT##", &fence(&stat))
        .replace("##STAGED_STATUS##", &fence(&status))
        .replace("##STAGED_NUMSTAT##", &fence(&numbers))
        .replace("##USER_PROMPT##", prompt);
    let model = request["model"]
        .as_str()
        .or(context.settings["commitMessageModel"].as_str());
    let effort = request["reasoningEffort"]
        .as_str()
        .or(context.settings["commitMessageReasoningEffort"].as_str());
    let source = git.source()?;
    let thread = source.call(
        "opencodex/thread/start",
        json!({"workingDirectory":git.path,"model":model,"ephemeral":true,"experimentalRawEvents":false}),
    )?;
    let thread_id = required(&thread["thread"], "id")?;
    let result = source.private_turn(
        thread_id,
        json!({
            "threadId":thread_id,"workingDirectory":git.path,"model":model,"effort":effort,
            "input":[{"type":"text","text":final_prompt,"textElements":[]}],
            "outputSchema":{"type":"object","additionalProperties":false,
                "required":["message"],"properties":{"message":{"type":"string","minLength":1}}}
        }),
    )?;
    if result["status"] != "completed" {
        let message = result["error"]["message"]
            .as_str()
            .map(str::trim)
            .filter(|message| !message.is_empty());
        return Err(io::Error::other(message.map(str::to_owned).unwrap_or_else(
            || {
                format!(
                    "Commit message generation {}.",
                    result["status"].as_str().unwrap_or("failed")
                )
            },
        )));
    }
    let answer = result["text"].as_str().ok_or_else(|| {
        io::Error::other("Commit message generation did not return a final answer.")
    })?;
    parse(answer)
}

/// Supplies a packaged fallback for independent daemon launches.
fn resource(context: &Context, key: &str, embedded: &'static str) -> io::Result<Cow<'static, str>> {
    match context.options[key].as_str() {
        Some(path) => fs::read_to_string(path).map(Cow::Owned),
        None => Ok(Cow::Borrowed(embedded)),
    }
}

/// Marks staged command output as data in the existing generation template.
fn fence(text: &str) -> String {
    format!("```\n{}\n```", text.trim())
}

/// Accepts the structured output schema and a Markdown fence from older model responses.
fn parse(answer: &str) -> io::Result<Value> {
    let mut text = answer.trim();
    if let Some(fenced) = text.strip_prefix("```") {
        text = if fenced
            .get(..4)
            .is_some_and(|language| language.eq_ignore_ascii_case("json"))
        {
            fenced[4..].trim_start()
        } else {
            fenced.trim_start()
        };
    }
    let text = text.strip_suffix("```").unwrap_or(text).trim_end();
    let response: Value = serde_json::from_str(text)
        .map_err(|_| invalid("Commit message generation returned invalid JSON."))?;
    let message = response["message"]
        .as_str()
        .map(str::trim)
        .filter(|message| !message.is_empty())
        .ok_or_else(|| invalid("Commit message generation returned an invalid response."))?;
    Ok(json!({"message":message}))
}
