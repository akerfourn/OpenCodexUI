pub(crate) mod chat;
mod command_details;
mod connection;
mod credentials;
mod http;
mod sharing;
mod transcript;

use std::io;
use std::path::Path;
use std::sync::{Mutex, mpsc};
use std::time::{Duration, Instant};

use opencodex_remote_protocol::{
    DEVICE_ACTIVATE, DEVICE_START, DEVICE_STATUS, DeviceActivate, DeviceBinding, DeviceChallenge,
    DeviceCheck, DeviceStart, DeviceStatus, POLL_INTERVAL, device_label, relay_origin, token,
    valid_token,
};
use serde_json::{Value, json};
use url::Url;

use crate::application_wire::{Incoming, invalid};
use crate::native_runtime::required;

use self::connection::{Connection, Phase};
use self::credentials::{Credentials, Profile};
use self::sharing::ProjectSharing;

/// Routes the dedicated local pairing controls independently of conversation requests.
pub(crate) fn supports(method: &str) -> bool {
    matches!(
        method,
        "remoteAccess.read"
            | "remoteAccess.begin"
            | "remoteAccess.cancel"
            | "remoteAccess.activate"
            | "remoteAccess.autoConnect"
            | "remoteAccess.connect"
            | "remoteAccess.disconnect"
            | "remoteAccess.unpair"
            | "remoteAccess.shareProject"
            | "remoteAccess.setSharingMode"
            | "remoteAccess.setCommandDetailsSharing"
    )
}

/// Manages the desktop-owned pairing and the optional outbound relay connection.
pub(crate) struct RemoteAccess {
    profile: Profile,
    http: ureq::Agent,
    state: Mutex<State>,
    incoming: mpsc::SyncSender<Incoming>,
}

struct State {
    pending: Option<Pending>,
    credentials: Option<Credentials>,
    connection: Option<Connection>,
}

struct Pending {
    origin: Url,
    label: String,
    challenge: DeviceChallenge,
    connection_token: String,
    expires: Instant,
    next_poll: Instant,
    account: Option<String>,
    unavailable: bool,
}

impl RemoteAccess {
    /// Restores opt-in startup behavior without delaying local Codex operations.
    pub fn open(path: &Path, incoming: mpsc::SyncSender<Incoming>) -> io::Result<Self> {
        let profile = Profile::open(path)?;
        let credentials = profile.load()?;
        let connection = credentials
            .as_ref()
            .filter(|credentials| credentials.auto_connect)
            .map(|credentials| Connection::start(credentials, incoming.clone()))
            .transpose()?;
        Ok(Self {
            profile,
            http: http::agent(),
            incoming,
            state: Mutex::new(State {
                pending: None,
                credentials,
                connection,
            }),
        })
    }

    /// Accepts only desktop IPC actions and returns a snapshot containing no private credentials.
    pub fn request(&self, method: &str, request: &Value, cache: &Path) -> io::Result<Value> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| io::Error::other("Remote access is unavailable."))?;
        match method {
            "remoteAccess.read" => state.poll(&self.http),
            "remoteAccess.begin" => self.begin(&mut state, request)?,
            "remoteAccess.cancel" => {
                state.pending = None;
            }
            "remoteAccess.activate" => self.activate(&mut state, requested_flag(request)?)?,
            "remoteAccess.autoConnect" => {
                let enabled = requested_flag(request)?;
                let credentials = state.credentials.as_mut().ok_or_else(no_pairing)?;
                self.profile.save(credentials, enabled)?;
                credentials.auto_connect = enabled;
            }
            "remoteAccess.connect" => {
                let credentials = state.credentials.as_ref().ok_or_else(no_pairing)?;
                if state.connection.as_ref().is_none_or(|connection| {
                    matches!(connection.phase(), Phase::Revoked | Phase::Replaced)
                }) {
                    state.connection = Some(Connection::start(credentials, self.incoming.clone())?);
                }
            }
            "remoteAccess.disconnect" => {
                state.connection = None;
            }
            "remoteAccess.unpair" => self.unpair(&mut state)?,
            "remoteAccess.shareProject" => self.share_project(&mut state, request, cache)?,
            "remoteAccess.setSharingMode" => {
                let mode = serde_json::from_value(request["mode"].clone())
                    .map_err(|_| invalid("Expected a valid project sharing mode."))?;
                self.update_sharing(&mut state, |sharing| {
                    sharing.sharing_mode = mode;
                    Ok(())
                })?;
            }
            "remoteAccess.setCommandDetailsSharing" => {
                let enabled = request["enabled"].as_bool().ok_or_else(|| {
                    invalid("Expected an explicit command details sharing preference.")
                })?;
                self.update_sharing(&mut state, |sharing| {
                    sharing.share_command_details = enabled;
                    Ok(())
                })?;
            }
            _ => return Err(invalid("Unknown remote access request.")),
        }
        Ok(state.snapshot(cache))
    }

    /// Applies the project's effective share state using the caller's source when supplied.
    fn share_project(&self, state: &mut State, request: &Value, cache: &Path) -> io::Result<()> {
        let project_id = required(request, "projectId")?;
        let source = if request.get("sourceId").is_some() {
            Some(required(request, "sourceId")?)
        } else {
            None
        };
        let enabled = request["enabled"]
            .as_bool()
            .ok_or_else(|| invalid("Expected an explicit project sharing preference."))?;
        self.update_sharing(state, |sharing| {
            sharing.set_project(cache, project_id, source, enabled)
        })
    }

    /// Persists a policy change before replacing the socket that carries the previous grants.
    fn update_sharing(
        &self,
        state: &mut State,
        update: impl FnOnce(&mut ProjectSharing) -> io::Result<()>,
    ) -> io::Result<()> {
        let credentials = state.credentials.as_ref().ok_or_else(no_pairing)?;
        let mut updated = credentials.clone();
        update(&mut updated.sharing)?;
        if updated.sharing == credentials.sharing {
            return Ok(());
        }
        self.profile.save(&updated, updated.auto_connect)?;
        let reconnect = state.connection.take().is_some_and(|connection| {
            matches!(
                connection.phase(),
                Phase::Connecting | Phase::Online | Phase::Reconnecting
            )
        });
        state.credentials = Some(updated);
        if reconnect {
            let credentials = state.credentials.as_ref().expect("updated pairing");
            state.connection = Some(Connection::start(credentials, self.incoming.clone())?);
        }
        Ok(())
    }

    /// Obtains a short code and keeps the separate registration proof local to the daemon.
    fn begin(&self, state: &mut State, request: &Value) -> io::Result<()> {
        if state.credentials.is_some() {
            return Err(invalid(
                "Revoke the current pairing before pairing another relay.",
            ));
        }
        let origin = relay_origin(required(request, "relayUrl")?)?;
        let label = device_label(required(request, "label")?)
            .ok_or_else(|| invalid("Expected a device name of up to 64 characters."))?;
        let challenge: DeviceChallenge = http::post(
            &self.http,
            &origin,
            DEVICE_START,
            &DeviceStart {
                label: label.to_owned(),
            },
        )?
        .ok_or_else(|| invalid("The relay pairing endpoint is unavailable."))?;
        if !valid_token(&challenge.device_code)
            || !valid_user_code(&challenge.user_code)
            || !(1..=600).contains(&challenge.expires_in)
        {
            return Err(invalid("The relay returned an invalid pairing code."));
        }
        let now = Instant::now();
        state.pending = Some(Pending {
            origin,
            label: label.to_owned(),
            connection_token: token()?,
            expires: now + Duration::from_secs(challenge.expires_in),
            challenge,
            next_poll: now,
            account: None,
            unavailable: false,
        });
        Ok(())
    }

    /// Confirms the approved account locally and persists an idempotent activation.
    fn activate(&self, state: &mut State, auto_connect: bool) -> io::Result<()> {
        state.poll(&self.http);
        let pending = state.pending.as_ref().ok_or_else(no_pairing)?;
        let account = pending
            .account
            .as_deref()
            .ok_or_else(|| invalid("Approve the code on the relay first."))?;
        let request = DeviceActivate {
            device_code: pending.challenge.device_code.clone(),
            token: pending.connection_token.clone(),
        };
        let binding: DeviceBinding =
            http::post(&self.http, &pending.origin, DEVICE_ACTIVATE, &request)?
                .ok_or_else(|| invalid("The pairing has expired. Request a new code."))?;
        if binding.account != account
            || binding.label != pending.label
            || uuid::Uuid::parse_str(&binding.id).is_err()
        {
            return Err(invalid("The relay changed the approved device identity."));
        }
        let credentials = Credentials {
            origin: pending.origin.clone(),
            binding,
            token: pending.connection_token.clone(),
            auto_connect,
            sharing: ProjectSharing::default(),
        };
        self.profile.save(&credentials, auto_connect)?;
        state.credentials = Some(credentials);
        state.pending = None;
        state.connection = Some(Connection::start(
            state.credentials.as_ref().expect("saved credentials"),
            self.incoming.clone(),
        )?);
        Ok(())
    }

    /// Disconnects immediately, keeps a retryable credential on failure, and clears it on revocation.
    fn unpair(&self, state: &mut State) -> io::Result<()> {
        let credentials = state.credentials.as_mut().ok_or_else(no_pairing)?;
        if credentials.auto_connect {
            self.profile.save(credentials, false)?;
            credentials.auto_connect = false;
        }
        state.connection = None;
        http::unpair(&self.http, &credentials.origin, &credentials.token)?;
        self.profile.clear()?;
        state.credentials = None;
        Ok(())
    }
}

impl State {
    /// Refreshes an expiring registration at a bounded interval while the settings page is open.
    fn poll(&mut self, agent: &ureq::Agent) {
        let Some(pending) = self.pending.as_mut() else {
            return;
        };
        let now = Instant::now();
        if now >= pending.expires {
            self.pending = None;
            return;
        }
        if pending.account.is_some() || now < pending.next_poll {
            return;
        }
        pending.next_poll = now + Duration::from_secs(POLL_INTERVAL);
        let check = DeviceCheck {
            device_code: pending.challenge.device_code.clone(),
        };
        match http::post(agent, &pending.origin, DEVICE_STATUS, &check) {
            Ok(Some(DeviceStatus::Pending)) => pending.unavailable = false,
            Ok(Some(DeviceStatus::Approved { account })) if device_label(&account).is_some() => {
                pending.account = Some(account);
                pending.unavailable = false;
            }
            Ok(None) => self.pending = None,
            _ => pending.unavailable = true,
        }
    }

    /// Exposes browser-visible codes and public pairing information through the IPC boundary.
    fn snapshot(&self, cache: &Path) -> Value {
        let pending = self.pending.as_ref().map(|pending| {
            json!({
                "relayUrl":pending.origin.as_str(),"userCode":pending.challenge.user_code,
                "account":pending.account,"unavailable":pending.unavailable
            })
        });
        let paired = self.credentials.as_ref().map(|credentials| {
            json!({
                "relayUrl":credentials.origin.as_str(),"label":credentials.binding.label,
                "account":credentials.binding.account,"autoConnect":credentials.auto_connect
            })
        });
        let phase = self
            .connection
            .as_ref()
            .map_or("disconnected", |connection| connection.phase().name());
        let sharing = self
            .credentials
            .as_ref()
            .map(|credentials| &credentials.sharing);
        let sharing_mode = sharing
            .map(|policy| policy.sharing_mode)
            .unwrap_or_default();
        let shared_project_ids = sharing
            .map(|policy| policy.shared_ids(cache))
            .unwrap_or_default();
        json!({"pending":pending,"paired":paired,"connection":phase,
            "sharingMode":sharing_mode,"sharedProjectIds":shared_project_ids,
            "shareCommandDetails":sharing.is_some_and(|policy| policy.share_command_details)})
    }
}

/// Limits displayed short codes to the wire format used by the relay.
fn valid_user_code(code: &str) -> bool {
    code.len() == 9
        && code.as_bytes()[4] == b'-'
        && code
            .bytes()
            .enumerate()
            .all(|(index, byte)| index == 4 || byte.is_ascii_uppercase() || byte.is_ascii_digit())
}

/// Requires an explicit desktop opt-in value.
fn requested_flag(request: &Value) -> io::Result<bool> {
    request["enabled"]
        .as_bool()
        .ok_or_else(|| invalid("Expected an explicit automatic connection preference."))
}

/// Gives actionable feedback when an operation requires a pairing.
fn no_pairing() -> io::Error {
    invalid("Pair this device with the relay first.")
}
