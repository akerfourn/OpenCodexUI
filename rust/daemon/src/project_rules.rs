use std::collections::BTreeSet;

use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use serde::Serialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::cache_queue::CacheError;
use crate::project_tasks::trim;

const COLUMNS: &str = "SELECT id,project_id,name,pattern_json,decision,justification,
    match_examples_json,not_match_examples_json,enabled,created_at,updated_at FROM project_command_rules";

/// Stores rule definitions without modifying a source's effective policy.
pub(crate) enum Operation {
    Create,
    Update,
    Delete,
}

impl Operation {
    /// Matches the operations that only edit the local draft.
    pub fn for_request(method: &str) -> Option<Self> {
        match method {
            "projectRules.create" => Some(Self::Create),
            "projectRules.update" => Some(Self::Update),
            "projectRules.delete" => Some(Self::Delete),
            _ => None,
        }
    }

    /// Reports an unavailable draft store using the established rule error.
    pub fn without_cache() -> Result<Value, CacheError> {
        Err(CacheError::Invalid(
            "Project command rule persistence is unavailable.",
        ))
    }

    /// Edits a draft under the same ordered SQLite writer as the other project settings.
    pub fn execute(self, database: &mut Connection, request: &Value) -> Result<Value, CacheError> {
        let transaction = database.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let result = match self {
            Self::Create => json!(create(&transaction, request)?),
            Self::Update => json!(update(&transaction, request)?),
            Self::Delete => {
                let id = text(request, "ruleId", "Rule id is required.")?;
                transaction.execute("DELETE FROM project_command_rules WHERE id=?1", [id])?;
                json!({"ok":true})
            }
        };
        transaction.commit()?;
        Ok(result)
    }
}

/// A saved draft with the same fields consumed by the desktop and policy renderer.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Rule {
    id: String,
    project_id: String,
    #[serde(flatten)]
    pub fields: RuleFields,
    created_at: String,
    updated_at: String,
}

/// User-editable rule fields independent of their storage identity.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RuleFields {
    pub name: String,
    pub pattern: Vec<String>,
    pub decision: String,
    pub justification: Option<String>,
    pub match_examples: Vec<String>,
    pub not_match_examples: Vec<String>,
    pub enabled: bool,
}

impl RuleFields {
    /// Normalizes text and checks the prefix-rule shape before persisting a draft.
    fn parse(value: &Value) -> Result<Self, CacheError> {
        let name = text(value, "name", "Rule name is required.")?.into();
        let pattern = strings(&value["pattern"], "Rule pattern must be a list.")?;
        if pattern.is_empty() {
            return Err(CacheError::Invalid("Rule pattern is required."));
        }
        let decision = decision(&value["decision"])
            .ok_or(CacheError::Invalid("Unsupported rule decision."))?
            .into();
        let justification = match &value["justification"] {
            Value::Null => None,
            Value::String(value) => Some(trim(value))
                .filter(|value| !value.is_empty())
                .map(str::to_owned),
            _ => {
                return Err(CacheError::Invalid(
                    "Rule justification must be text or null.",
                ));
            }
        };
        Ok(Self {
            name,
            pattern,
            decision,
            justification,
            match_examples: strings(
                &value["matchExamples"],
                "Rule match examples must be a list.",
            )?,
            not_match_examples: strings(
                &value["notMatchExamples"],
                "Rule non-match examples must be a list.",
            )?,
            enabled: value["enabled"] == true,
        })
    }
}

impl Rule {
    /// Reads the stable legacy projection including malformed historical example lists.
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            project_id: row.get(1)?,
            fields: RuleFields {
                name: row.get(2)?,
                pattern: decode(&row.get::<_, String>(3)?),
                decision: row.get(4)?,
                justification: row.get(5)?,
                match_examples: decode(&row.get::<_, String>(6)?),
                not_match_examples: decode(&row.get::<_, String>(7)?),
                enabled: row.get(8)?,
            },
            created_at: row.get(9)?,
            updated_at: row.get(10)?,
        })
    }
}

/// Reads the same ordered draft for display and file generation.
pub(crate) fn list(database: &Connection, project: &str) -> rusqlite::Result<Vec<Rule>> {
    database
        .prepare(&format!(
            "{COLUMNS} WHERE project_id=?1 ORDER BY created_at,name,id"
        ))?
        .query_map([project], Rule::from_row)?
        .collect()
}

/// Reads only the explicit rule identity supplied by its editor.
fn read(database: &Connection, id: &str) -> Result<Rule, CacheError> {
    database
        .query_row(&format!("{COLUMNS} WHERE id=?1"), [id], Rule::from_row)
        .optional()?
        .ok_or(CacheError::Invalid("Project command rule not found."))
}

/// Inserts a new draft and preserves its association with the project.
fn create(database: &Connection, value: &Value) -> Result<Rule, CacheError> {
    let project = text(value, "projectId", "Project id is required.")?;
    let fields = RuleFields::parse(value)?;
    let id = Uuid::new_v4().to_string();
    database.execute(
        "INSERT INTO project_command_rules(id,project_id,name,pattern_json,decision,justification,
         match_examples_json,not_match_examples_json,enabled,created_at,updated_at)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,
         strftime('%Y-%m-%dT%H:%M:%fZ','now'),strftime('%Y-%m-%dT%H:%M:%fZ','now'))",
        params![
            id,
            project,
            fields.name,
            json!(fields.pattern).to_string(),
            fields.decision,
            fields.justification,
            json!(fields.match_examples).to_string(),
            json!(fields.not_match_examples).to_string(),
            fields.enabled
        ],
    )?;
    read(database, &id)
}

/// Merges edits with the current draft within the writer transaction.
fn update(database: &Connection, value: &Value) -> Result<Rule, CacheError> {
    let id = text(value, "ruleId", "Rule id is required.")?;
    let patch = value["patch"]
        .as_object()
        .ok_or(CacheError::Invalid("Invalid command rule patch."))?;
    let mut current = json!(read(database, id)?.fields);
    for (field, value) in patch {
        if !value.is_null() || field == "justification" {
            current[field] = value.clone();
        }
    }
    let fields = RuleFields::parse(&current)?;
    database.execute(
        "UPDATE project_command_rules SET name=?1,pattern_json=?2,decision=?3,justification=?4,
         match_examples_json=?5,not_match_examples_json=?6,enabled=?7,updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now')
         WHERE id=?8",
        params![fields.name, json!(fields.pattern).to_string(), fields.decision, fields.justification,
            json!(fields.match_examples).to_string(), json!(fields.not_match_examples).to_string(), fields.enabled, id],
    )?;
    read(database, id)
}

/// Accepts only decisions recognized by Codex and the desktop contract.
pub(crate) fn decision(value: &Value) -> Option<&str> {
    value
        .as_str()
        .filter(|value| matches!(*value, "allow" | "prompt" | "forbidden"))
}

/// Keeps the user's ordering of nonempty tokens and examples while removing duplicates.
fn strings(value: &Value, message: &'static str) -> Result<Vec<String>, CacheError> {
    let values = value.as_array().ok_or(CacheError::Invalid(message))?;
    let mut seen = BTreeSet::new();
    let mut result = Vec::new();
    for item in values {
        let item = trim(item.as_str().ok_or(CacheError::Invalid(message))?);
        if !item.is_empty() && seen.insert(item) {
            result.push(item.to_owned());
        }
    }
    Ok(result)
}

/// Preserves the fallback of old malformed JSON string lists.
fn decode(value: &str) -> Vec<String> {
    serde_json::from_str(value).unwrap_or_default()
}

/// Reads required text with the legacy whitespace rules.
fn text<'a>(value: &'a Value, field: &str, message: &'static str) -> Result<&'a str, CacheError> {
    value[field]
        .as_str()
        .map(trim)
        .filter(|text| !text.is_empty())
        .ok_or(CacheError::Invalid(message))
}
