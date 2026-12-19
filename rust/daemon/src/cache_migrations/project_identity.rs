use std::io;

use sha2::{Digest, Sha256};

/// Stores the source-scoped identity introduced by schema 16.
pub(super) struct Identity {
    pub id: String,
    pub path: String,
    pub name: String,
}

/// Reproduces the historical JavaScript trimming rules for paths and command strings.
pub(super) fn trim_legacy(value: &str) -> &str {
    value.trim_matches(|character: char| {
        (character.is_whitespace() && character != '\u{85}') || character == '\u{feff}'
    })
}

/// Computes the same source/path key as the Node schema 16 migration.
pub(super) fn historic_identity(value: &str, source: &str) -> io::Result<Option<Identity>> {
    let value = trim_legacy(value);
    if value.is_empty() {
        return Ok(None);
    }
    let path = if value.starts_with('/') {
        normalize_unix(&value.replace('\\', "/"), true)
    } else if is_windows_path(value) {
        normalize_windows(value, true)
    } else {
        resolve_relative(value)?
    };
    let source = if source.is_empty() { "orphan" } else { source };
    let key = if is_windows_path(&path) {
        path.replace('\\', "/").to_lowercase()
    } else {
        path.clone()
    };
    let id = format!("{:x}", Sha256::digest(format!("{source}:{key}")));
    let name = basename(&path).unwrap_or(&path).to_owned();
    Ok(Some(Identity { id, path, name }))
}

/// Matches the path classifier used by the legacy catalogue independent of the current host.
fn is_windows_path(value: &str) -> bool {
    value.starts_with("\\\\")
        || matches!(
            value.as_bytes(),
            [b'a'..=b'z' | b'A'..=b'Z', b':', b'\\' | b'/', ..]
        )
}

/// Returns the label Node obtains from the normalized path.
fn basename(path: &str) -> Option<&str> {
    let name = if is_windows_path(path) {
        let tail = if path.starts_with("\\\\") {
            path
        } else {
            &path[2..]
        };
        tail.trim_end_matches('\\').rsplit('\\').next()
    } else {
        path.trim_end_matches('/').rsplit('/').next()
    };
    name.filter(|name| !name.is_empty())
}

/// Resolves early relative paths against the process working directory, as the legacy app does.
fn resolve_relative(path: &str) -> io::Result<String> {
    let absolute = std::path::absolute(path)?;
    let absolute = absolute.to_str().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "The cache's working directory is not UTF-8.",
        )
    })?;
    if cfg!(windows) {
        Ok(normalize_windows(absolute, false))
    } else {
        Ok(normalize_unix(absolute, false))
    }
}

/// Normalizes absolute POSIX paths without reading the filesystem.
fn normalize_unix(value: &str, preserve_trailing: bool) -> String {
    let normalized = components(value, '/').join("/");
    let mut path = format!("/{normalized}");
    if !normalized.is_empty() && preserve_trailing && value.ends_with('/') {
        path.push('/');
    }
    path
}

/// Normalizes absolute drive and UNC paths on every host.
fn normalize_windows(value: &str, preserve_trailing: bool) -> String {
    let value = value.replace('/', "\\");
    let (mut root, tail) = windows_root(&value);
    let normalized = components(tail, '\\').join("\\");
    root.push_str(&normalized);
    if !normalized.is_empty() && preserve_trailing && value.ends_with('\\') {
        root.push('\\');
    }
    root
}

/// Extracts the drive or share root before resolving dot components.
fn windows_root(value: &str) -> (String, &str) {
    if matches!(
        value.as_bytes(),
        [b'a'..=b'z' | b'A'..=b'Z', b':', b'\\', ..]
    ) {
        return (value[..3].to_owned(), &value[3..]);
    }
    if let Some(after_prefix) = value.strip_prefix("\\\\")
        && let Some((server, shares)) = after_prefix.split_once('\\')
        && !server.is_empty()
    {
        let shares = shares.trim_start_matches('\\');
        let (share, tail) = shares.split_once('\\').unwrap_or((shares, ""));
        if !share.is_empty() {
            return (format!("\\\\{server}\\{share}\\"), tail);
        }
    }
    ("\\".into(), value)
}

/// Folds dot components without allowing parent hops to remove the already resolved root.
fn components(value: &str, separator: char) -> Vec<&str> {
    let mut result = Vec::new();
    for component in value.split(separator) {
        match component {
            "" | "." => {}
            ".." => {
                result.pop();
            }
            component => result.push(component),
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_legacy_identity_should_match_node_on_windows_and_posix_source_paths() {
        for (input, source, path, name, id) in [
            (
                r" C:/sample\old\..\Team\ ",
                "remote",
                r"C:\sample\Team\",
                "Team",
                "ddd9fb933be3ecbea72181c97c05048175d8b4a5449d194f5737e163f1237d95",
            ),
            (
                r"\\server\share\more\..\Repos\",
                "source-a",
                r"\\server\share\Repos\",
                "Repos",
                "8673a44c188e2a29ed2c78286d6fa3273a857dee9bb03f368e71fd6f53c93bc7",
            ),
            (
                r"C:\",
                "orphan",
                r"C:\",
                r"C:\",
                "0166c70e7a568aec9999a564137c0fc37363476663af6f7ac4431c4e65a19145",
            ),
            (
                r" /srv/name\literal ",
                "orphan",
                "/srv/name/literal",
                "literal",
                "7550c6dee2ac4d246cd3a8379b32e76288d4717160e82a3921c4634a3548ba23",
            ),
        ] {
            let identity = historic_identity(input, source).unwrap().unwrap();
            assert_eq!(
                (
                    identity.path.as_str(),
                    identity.name.as_str(),
                    identity.id.as_str()
                ),
                (path, name, id)
            );
        }
    }
}
