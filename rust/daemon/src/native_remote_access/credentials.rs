use std::collections::BTreeMap;
use std::io;
use std::path::Path;

use opencodex_remote_protocol::{DeviceBinding, relay_origin, valid_token};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use url::Url;

use crate::application_wire::invalid;
use crate::json_file::JsonFile;

#[cfg(windows)]
mod windows;

/// Keeps the relay credential outside the settings and renderer DTOs.
#[derive(Clone)]
pub struct Credentials {
    pub origin: Url,
    pub binding: DeviceBinding,
    pub token: String,
    pub auto_connect: bool,
    pub shared_projects: SharedProjects,
}

pub type SharedProjects = BTreeMap<String, ProjectGrant>;

/// Binds a share to its persisted project incarnation and source.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectGrant {
    pub source_id: String,
    pub created_at: String,
}

/// Stores the paired device beside the profile with a single writer.
pub struct Profile {
    file: JsonFile,
    _lock: std::fs::File,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Stored {
    origin: String,
    binding: DeviceBinding,
    credential: String,
    auto_connect: bool,
    #[serde(default)]
    shared_projects: SharedProjects,
}

impl Profile {
    /// Keeps two local daemon processes from replacing the same profile pairing.
    pub fn open(path: &Path) -> io::Result<Self> {
        let file = JsonFile::new(path, "remote-access.json");
        let lock = file.open_lock()?;
        lock.try_lock()
            .map_err(|error| io::Error::other(error.to_string()))?;
        Ok(Self { file, _lock: lock })
    }

    /// Restores an existing binding without sending the credential to the renderer.
    pub fn load(&self) -> io::Result<Option<Credentials>> {
        let Some(value) = self.file.read_checked()? else {
            return Ok(None);
        };
        let stored: Option<Stored> =
            serde_json::from_value(value).map_err(|_| invalid("Invalid remote access profile."))?;
        let Some(stored) = stored else {
            return Ok(None);
        };
        let origin = relay_origin(&stored.origin)?;
        let token = unprotect(stored.credential)?;
        if !valid_token(&token) {
            return Err(invalid("Invalid saved relay credential."));
        }
        Ok(Some(Credentials {
            origin,
            token,
            binding: stored.binding,
            auto_connect: stored.auto_connect,
            shared_projects: stored.shared_projects,
        }))
    }

    /// Saves the confirmed binding atomically before an outbound connection starts.
    pub fn save(&self, credentials: &Credentials, auto_connect: bool) -> io::Result<()> {
        let stored = Stored {
            origin: credentials.origin.to_string(),
            binding: credentials.binding.clone(),
            credential: protect(&credentials.token)?,
            auto_connect,
            shared_projects: credentials.shared_projects.clone(),
        };
        self.file
            .write_private(&serde_json::to_value(stored).map_err(io::Error::other)?)
    }

    /// Removes the saved binding after its credential has been revoked.
    pub fn clear(&self) -> io::Result<()> {
        self.file.write_private(&Value::Null)
    }
}

/// Relies on the owner-only file on Unix and the current user's DPAPI key on Windows.
fn protect(token: &str) -> io::Result<String> {
    #[cfg(windows)]
    return windows::protect(token);
    #[cfg(not(windows))]
    Ok(token.to_owned())
}

/// Opens the credential using the protection applied on this platform.
fn unprotect(credential: String) -> io::Result<String> {
    #[cfg(windows)]
    return windows::unprotect(&credential);
    #[cfg(not(windows))]
    Ok(credential)
}
