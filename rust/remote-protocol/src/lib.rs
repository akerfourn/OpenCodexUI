use std::io;
use std::net::IpAddr;

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use url::{Host, Url};

mod chat;
pub use chat::*;

pub const DEVICE_START: &str = "/api/v1/device/start";
pub const DEVICE_STATUS: &str = "/api/v1/device/status";
pub const DEVICE_ACTIVATE: &str = "/api/v1/device/activate";
pub const DEVICE_CONNECTION: &str = "/api/v1/device/connection";
pub const DEVICE_SOCKET: &str = "/api/v1/device/socket";
pub const READY: &str = "ready";
pub const REVOKED: u16 = 4001;
pub const REPLACED: u16 = 4002;
pub const MAX_FRAME_SIZE: usize = 1024;
pub const POLL_INTERVAL: u64 = 3;

/// Registration from the daemon before a browser has approved the device.
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeviceStart {
    pub label: String,
}

/// Keeps the code displayed to the user separate from the daemon's private credential.
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceChallenge {
    pub user_code: String,
    pub device_code: String,
    pub expires_in: u64,
}

/// Proves ownership of a device registration when reading its approval status.
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeviceCheck {
    pub device_code: String,
}

/// Reports browser approval so the desktop can show the account before enabling access.
#[derive(Deserialize, Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub enum DeviceStatus {
    Pending,
    Approved { account: String },
}

/// Uses a daemon-generated connection token so the same activation can be retried.
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeviceActivate {
    pub device_code: String,
    pub token: String,
}

/// Public information about a paired instance.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct DeviceBinding {
    pub id: String,
    pub label: String,
    pub account: String,
}

/// Creates an opaque 256-bit token using the operating system's random source.
pub fn token() -> io::Result<String> {
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes).map_err(|error| io::Error::other(error.to_string()))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

/// Checks the random token's encoding before using it as a credential.
pub fn valid_token(token: &str) -> bool {
    let mut bytes = [0; 33];
    token.len() == 43 && URL_SAFE_NO_PAD.decode_slice(token, &mut bytes) == Ok(32)
}

/// Accepts an HTTPS origin or an HTTP loopback origin for local testing.
pub fn relay_origin(input: &str) -> io::Result<Url> {
    let parse_error = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "Expected an HTTPS relay origin.",
        )
    };
    let url = Url::parse(input.trim()).map_err(|_| parse_error())?;
    let Some(host) = url.host() else {
        return Err(parse_error());
    };
    let loopback = match host {
        Host::Domain(domain) => domain == "localhost",
        Host::Ipv4(ip) => IpAddr::V4(ip).is_loopback(),
        Host::Ipv6(ip) => IpAddr::V6(ip).is_loopback(),
    };
    let is_secure = url.scheme() == "https" || (url.scheme() == "http" && loopback);
    if !is_secure
        || url.path() != "/"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(parse_error());
    }
    Ok(url)
}

/// Accepts a human-readable label without allowing controls into the two interfaces.
pub fn device_label(label: &str) -> Option<&str> {
    let label = label.trim();
    if label.is_empty() || label.chars().count() > 64 || label.chars().any(char::is_control) {
        return None;
    }
    Some(label)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_relay_origin_should_allow_plain_http_only_for_loopback() {
        assert!(relay_origin("http://127.0.0.1:8765").is_ok());
        assert!(relay_origin("http://[::1]:8765").is_ok());
        assert!(relay_origin("https://relay.example.org").is_ok());
        for invalid in [
            "http://192.168.1.20:8765",
            "https://user@relay.example.org",
            "https://relay.example.org/path",
            "https://relay.example.org/?code=test",
        ] {
            assert!(relay_origin(invalid).is_err(), "{invalid}");
        }
    }
}
