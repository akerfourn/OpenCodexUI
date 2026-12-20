use std::io;
use std::path::Path;

use serde_json::{Map, Value, json};

use crate::json_file::JsonFile;

const VERSION: u64 = 1;
const MAX_EMOJI_LENGTH: usize = 32;
const MAX_ALIAS_LENGTH: usize = 120;
const MAX_ALIASES: usize = 100;

/// Owns the complete versioned set of user emoji alias overrides.
pub(crate) struct EmojiCatalog(JsonFile);

impl EmojiCatalog {
    /// Reuses the aliases saved by existing desktop profiles.
    pub fn new(directory: &Path) -> Self {
        Self(JsonFile::new(directory, "emoji-overrides.json"))
    }

    /// Reads a normalized snapshot, including changes from another desktop session.
    pub fn read(&self) -> Value {
        normalize(&self.0.read().unwrap_or_default())
    }

    /// Saves a validated snapshot with atomic replacement.
    pub fn update(&self, value: &Value) -> io::Result<Value> {
        let updated = normalize(value);
        self.0.write(&updated)?;
        Ok(updated)
    }
}

/// Normalizes the saved schema and excludes entries with no effective aliases.
fn normalize(value: &Value) -> Value {
    let mut overrides = Map::new();
    if value["schemaVersion"].as_f64() == Some(VERSION as f64)
        && let Some(entries) = value["overrides"].as_object()
    {
        for (emoji, raw) in entries {
            if emoji.is_empty()
                || emoji == "__proto__"
                || emoji.encode_utf16().count() > MAX_EMOJI_LENGTH
            {
                continue;
            }
            let added = aliases(&raw["addedAliases"]);
            let removed = aliases(&raw["removedDefaultAliases"]);
            if !added.is_empty() || !removed.is_empty() {
                overrides.insert(
                    emoji.clone(),
                    json!({ "addedAliases": added, "removedDefaultAliases": removed }),
                );
            }
        }
    }
    json!({ "schemaVersion": VERSION, "overrides": overrides })
}

/// Trims and deduplicates bounded aliases with the desktop's existing string semantics.
fn aliases(value: &Value) -> Vec<&str> {
    let mut result = Vec::new();
    for alias in value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        let alias = alias.trim_matches(|character: char| {
            character == '\u{feff}' || (character != '\u{85}' && character.is_whitespace())
        });
        if alias.is_empty()
            || alias.encode_utf16().count() > MAX_ALIAS_LENGTH
            || result.contains(&alias)
        {
            continue;
        }
        result.push(alias);
        if result.len() == MAX_ALIASES {
            break;
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_catalog_should_preserve_valid_aliases_from_desktop_profiles() {
        let saved = json!({ "schemaVersion": 1, "overrides": {
            "😺": { "addedAliases": ["\u{feff}chat ", "chat", "", 5], "removedDefaultAliases": [" cat"] },
            "😀".repeat(17): { "addedAliases": ["too long in UTF-16"] },
            "🐒": { "addedAliases": [] }
        } });

        assert_eq!(
            normalize(&saved),
            json!({ "schemaVersion": 1, "overrides": {
            "😺": { "addedAliases": ["chat"], "removedDefaultAliases": ["cat"] }
        } })
        );
    }
}
