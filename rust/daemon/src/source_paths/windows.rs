use std::io;

use crate::application_wire::invalid;

/// Detects an absolute drive prefix or the two separators of a UNC path.
pub(super) fn has_prefix(path: &str) -> bool {
    let bytes = path.as_bytes();
    matches!(bytes, [drive, b':', b'\\' | b'/', ..] if drive.is_ascii_alphabetic())
        || matches!(bytes, [b'\\' | b'/', b'\\' | b'/', ..])
}

/// Normalizes ordinary Windows paths without asking the host to resolve them.
pub(super) fn normalize(path: &str) -> io::Result<String> {
    let path = path.replace('/', "\\");
    let mut result;
    let mut parts;
    if let Some(unc) = path.strip_prefix("\\\\") {
        parts = unc.split('\\');
        let server = parts.next().filter(|value| literal_component(value));
        let share = parts.next().filter(|value| literal_component(value));
        let (Some(server), Some(share)) = (server, share) else {
            return Err(invalid(
                "Choose an absolute Windows share path on the Codex source.",
            ));
        };
        result = format!("\\\\{server}\\{share}\\");
    } else if has_prefix(&path) {
        result = path[..3].to_owned();
        parts = path[3..].split('\\');
    } else {
        return Err(invalid(
            "Choose an absolute Windows path on the Codex source.",
        ));
    }

    for component in parts.filter(|value| !matches!(*value, "" | ".")) {
        if !literal_component(component) {
            return Err(invalid(
                "Choose a literal Windows path on the Codex source.",
            ));
        }
        if !result.ends_with('\\') {
            result.push('\\');
        }
        result.push_str(component);
    }
    Ok(result)
}

/// Rejects ambiguous Win32 spelling and device or stream syntax in path components.
fn literal_component(value: &str) -> bool {
    if value.is_empty()
        || value.ends_with(['.', ' '])
        || value.contains([':', '*', '?', '"', '<', '>', '|'])
        || value.chars().any(char::is_control)
    {
        return false;
    }
    let stem = value.split('.').next().unwrap_or_default().trim_end();
    let name = stem.to_ascii_uppercase();
    if matches!(name.as_str(), "CON" | "PRN" | "AUX" | "NUL") {
        return false;
    }
    let suffix = name
        .strip_prefix("COM")
        .or_else(|| name.strip_prefix("LPT"));
    !matches!(
        suffix,
        Some("1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³")
    )
}
