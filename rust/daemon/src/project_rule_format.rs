use std::fmt::Write as _;
use std::io;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::application_wire::invalid;
use crate::project_rules::{Rule, RuleFields, decision};
use crate::project_tasks::{is_whitespace, trim};

const HEADER: &str = "# This file is managed by OpenCodexUI.\n# Manual edits may be overwritten.\n";

/// Produces the same stable policy text and hash as the compatibility backend.
pub(crate) fn render(rules: &[Rule]) -> String {
    let mut content = HEADER.to_owned();
    for (index, rule) in rules.iter().filter(|rule| rule.fields.enabled).enumerate() {
        if index != 0 {
            content.push('\n');
        }
        append(&mut content, &rule.fields);
    }
    content
}

/// Writes one Starlark rule using escaped string literals and single-line comment text.
fn append(content: &mut String, rule: &RuleFields) {
    let title = rule
        .name
        .split(['\r', '\n'])
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    writeln!(content, "# OpenCodexUI rule: {}", trim(&title)).expect("write to string");
    writeln!(content, "prefix_rule(").expect("write to string");
    writeln!(content, "    pattern = {},", strings(&rule.pattern)).expect("write to string");
    writeln!(content, "    decision = {},", json!(rule.decision)).expect("write to string");
    if let Some(justification) = rule
        .justification
        .as_deref()
        .map(trim)
        .filter(|text| !text.is_empty())
    {
        writeln!(content, "    justification = {},", json!(justification))
            .expect("write to string");
    }
    if !rule.match_examples.is_empty() {
        writeln!(content, "    match = {},", strings(&rule.match_examples))
            .expect("write to string");
    }
    if !rule.not_match_examples.is_empty() {
        writeln!(
            content,
            "    not_match = {},",
            strings(&rule.not_match_examples)
        )
        .expect("write to string");
    }
    content.push_str(")\n");
}

/// Keeps the legacy spacing and order of each quoted token.
fn strings(values: &[String]) -> String {
    let items = values
        .iter()
        .map(|value| json!(value).to_string())
        .collect::<Vec<_>>();
    format!("[{}]", items.join(", "))
}

/// Supplies the same normalized content digest used by the rule file state table.
pub(crate) fn hash(content: &str) -> String {
    format!("{:x}", Sha256::digest(content.as_bytes()))
}

/// Parses the UI's command text into arguments for policy evaluation without running a command shell.
pub(crate) fn tokenize(text: &str) -> io::Result<Vec<String>> {
    let mut tokens = Vec::new();
    let mut token = String::new();
    let mut quote = None;
    let mut escaped = false;
    let mut started = false;
    for character in trim(text).chars() {
        if escaped {
            token.push(character);
            escaped = false;
            continue;
        }
        if character == '\\' && quote != Some('\'') {
            escaped = true;
            started = true;
            continue;
        }
        match quote {
            Some(delimiter) if character == delimiter => quote = None,
            Some(_) => token.push(character),
            None if matches!(character, '\'' | '"') => {
                quote = Some(character);
                started = true;
            }
            None if is_whitespace(character) => {
                if started {
                    tokens.push(std::mem::take(&mut token));
                    started = false;
                }
            }
            None => {
                token.push(character);
                started = true;
            }
        }
    }
    if escaped || quote.is_some() {
        return Err(invalid(
            "The command contains an unterminated quote or escape.",
        ));
    }
    if started {
        tokens.push(token);
    }
    if tokens.is_empty() {
        return Err(invalid("A command is required."));
    }
    Ok(tokens)
}

/// Exposes the external policy check's exit status and recognized prefix matches.
pub(crate) fn result(command: Vec<String>, response: &Value) -> Value {
    let stdout = response["stdout"].as_str().unwrap_or_default();
    let parsed = serde_json::from_str::<Value>(stdout);
    let (decision, matches, error) = match &parsed {
        Ok(value) if value.is_object() => (decision(&value["decision"]), matches(value), None),
        Ok(_) => (
            None,
            Vec::new(),
            Some("Codex returned an invalid policy result.".to_owned()),
        ),
        Err(error) => (None, Vec::new(), Some(error.to_string())),
    };
    json!({
        "command":command,"decision":decision,"matchedRules":matches,"parseError":error,
        "stdout":stdout,"stderr":response["stderr"],"exitCode":response["exitCode"],
    })
}

/// Drops non-prefix matches and forwards only complete matches in the established DTO.
fn matches(result: &Value) -> Vec<Value> {
    result["matchedRules"].as_array().into_iter().flatten().filter_map(|item| {
        let rule = &item["prefixRuleMatch"];
        let decision = decision(&rule["decision"])?;
        let prefix = rule["matchedPrefix"].as_array()?;
        if prefix.is_empty() || prefix.iter().any(|token| !token.is_string()) {
            return None;
        }
        Some(json!({"decision":decision,"matchedPrefix":prefix,"justification":rule["justification"].as_str()}))
    }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_tokenizer_should_preserve_empty_and_literal_arguments_when_checking_a_rule() {
        assert_eq!(
            tokenize(r#"git  "a b" '' c\ d '$literal'"#).unwrap(),
            ["git", "a b", "", "c d", "$literal"]
        );
        assert!(
            tokenize("git 'unterminated")
                .unwrap_err()
                .to_string()
                .contains("unterminated")
        );
    }
}
