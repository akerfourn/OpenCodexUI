use std::io;
use std::time::Duration;

use opencodex_remote_protocol::DEVICE_CONNECTION;
use serde::Serialize;
use serde::de::DeserializeOwned;
use url::Url;

use crate::application_wire::invalid;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// Builds the desktop client without following redirects containing relay credentials.
pub fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .max_redirects(0)
        .timeout_global(Some(REQUEST_TIMEOUT))
        .http_status_as_error(false)
        .build()
        .into()
}

/// Sends only the expected JSON shape to an explicit pairing endpoint.
pub fn post<T: DeserializeOwned>(
    agent: &ureq::Agent,
    origin: &Url,
    path: &str,
    body: &impl Serialize,
) -> io::Result<Option<T>> {
    let url = origin.join(path).map_err(io::Error::other)?;
    let data = serde_json::to_vec(body).map_err(io::Error::other)?;
    let mut response = agent
        .post(url.as_str())
        .header("Content-Type", "application/json")
        .send(data.as_slice())
        .map_err(|_| unavailable())?;
    match response.status().as_u16() {
        200 => {
            let data = response
                .body_mut()
                .with_config()
                .limit(4096)
                .read_to_vec()
                .map_err(|_| unavailable())?;
            Ok(Some(serde_json::from_slice(&data).map_err(|_| {
                invalid("The relay returned an invalid pairing response.")
            })?))
        }
        404 => Ok(None),
        429 => Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "The relay is busy. Retry shortly.",
        )),
        _ => Err(invalid("The relay refused the pairing request.")),
    }
}

/// Revokes the saved credential, accepting that the owner may have already removed it.
pub fn unpair(agent: &ureq::Agent, origin: &Url, token: &str) -> io::Result<()> {
    let url = origin.join(DEVICE_CONNECTION).map_err(io::Error::other)?;
    let response = agent
        .delete(url.as_str())
        .header("Authorization", format!("Bearer {token}"))
        .call()
        .map_err(|_| unavailable())?;
    match response.status().as_u16() {
        204 => Ok(()),
        _ => Err(invalid("The relay could not revoke this device.")),
    }
}

/// Reports an unreachable relay without including its credentials in errors.
fn unavailable() -> io::Error {
    io::Error::new(
        io::ErrorKind::ConnectionAborted,
        "Unable to contact the relay.",
    )
}
