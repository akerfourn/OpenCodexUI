use std::sync::{Arc, Mutex, MutexGuard};

use axum::extract::ws::WebSocketUpgrade;
use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router, middleware};
use opencodex_remote_protocol::{
    CHAT_VERSION, CHAT_VERSION_HEADER, COMMAND_DETAILS_HEADER, COMMAND_DETAILS_VERSION,
    DEVICE_ACTIVATE, DEVICE_CONNECTION, DEVICE_SOCKET, DEVICE_START, DEVICE_STATUS, DeviceActivate,
    DeviceBinding, DeviceCheck, DeviceStart, MAX_CHAT_FRAME, MAX_FRAME_SIZE, valid_token,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use url::Url;

use crate::presence::{self, Presence};
use crate::store::{SESSION_SECONDS, Store, StoreError, unix_time};

mod chat;

type Result<T> = std::result::Result<T, StoreError>;

const MAX_BODY_BYTES: usize = 4096;
const CONTENT_POLICY: &str = "default-src 'self'; base-uri 'none'; form-action 'self'; \
    frame-ancestors 'none'; object-src 'none'";

#[derive(Clone)]
struct Relay {
    origin: String,
    secure: bool,
    inner: Arc<Mutex<Registry>>,
}

struct Registry {
    store: Store,
    presence: Presence,
    login: RateWindow,
    starts: RateWindow,
    code_attempts: RateWindow,
    device_requests: RateWindow,
    chat_requests: RateWindow,
}

#[derive(Default)]
struct RateWindow {
    interval: i64,
    count: u32,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Login {
    name: String,
    access_key: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PairingCode {
    user_code: String,
}

#[derive(Serialize)]
struct Instance {
    #[serde(flatten)]
    device: DeviceBinding,
    online: bool,
    #[serde(rename = "chatAvailable")]
    chat_available: bool,
}

/// Mounts a same-origin browser UI and a separate, bearer-authenticated daemon connection.
pub fn router(store: Store, origin: Url) -> Router {
    let relay = Relay {
        origin: origin.origin().ascii_serialization(),
        secure: origin.scheme() == "https",
        inner: Arc::new(Mutex::new(Registry {
            store,
            presence: Presence::default(),
            login: RateWindow::default(),
            starts: RateWindow::default(),
            code_attempts: RateWindow::default(),
            device_requests: RateWindow::default(),
            chat_requests: RateWindow::default(),
        })),
    };
    Router::new()
        .route("/", get(index))
        .route("/app.js", get(script))
        .route(
            "/reader.js",
            get(|| async { javascript(include_str!("../../../apps/remote-web/reader.js")) }),
        )
        .route(
            "/transcript.mjs",
            get(|| async { javascript(include_str!("../../../apps/remote-web/transcript.mjs")) }),
        )
        .route(
            "/chat-turn-structure.mjs",
            get(|| async {
                javascript(include_str!(
                    "../../../packages/opencodex-ui/src/stores/chat/chatTurnStructure.mjs"
                ))
            }),
        )
        .route(
            "/reader-turns.mjs",
            get(|| async { javascript(include_str!("../../../apps/remote-web/reader-turns.mjs")) }),
        )
        .route(
            "/reader-command.mjs",
            get(|| async {
                javascript(include_str!("../../../apps/remote-web/reader-command.mjs"))
            }),
        )
        .route("/reader-format.js", get(reader_format))
        .route("/reader-format.mjs", get(reader_format))
        .route("/styles.css", get(styles))
        .route("/api/v1/session", post(login).delete(logout))
        .route("/api/v1/instances", get(instances))
        .route("/api/v1/instances/{id}", delete(revoke))
        .route("/api/v1/instances/{id}/chat", post(chat::read))
        .route("/api/v1/approve/preview", post(preview_pairing))
        .route("/api/v1/approve", post(approve))
        .route(DEVICE_START, post(start_device))
        .route(DEVICE_STATUS, post(device_status))
        .route(DEVICE_ACTIVATE, post(activate_device))
        .route(DEVICE_CONNECTION, delete(unpair_device))
        .route(DEVICE_SOCKET, get(connect_device))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .layer(middleware::map_response(protect_response))
        .with_state(relay)
}

impl Relay {
    /// Locks SQLite and connection bookkeeping together without awaiting any network I/O.
    fn registry(&self) -> Result<MutexGuard<'_, Registry>> {
        self.inner
            .lock()
            .map_err(|_| std::io::Error::other("Relay registry poisoned.").into())
    }

    /// Checks the origin of requests that can change browser state.
    fn require_origin(&self, headers: &HeaderMap) -> Result<()> {
        if headers
            .get(header::ORIGIN)
            .and_then(|value| value.to_str().ok())
            != Some(&self.origin)
        {
            return Err(StoreError::Unauthorized);
        }
        Ok(())
    }

    /// Uses a host-only secure cookie in deployments and a separate name for loopback.
    fn cookie_name(&self) -> &'static str {
        if self.secure {
            "__Host-opencodex-relay"
        } else {
            "opencodex-relay-local"
        }
    }

    /// Accepts exactly one session credential from the browser cookie headers.
    fn session_token<'a>(&self, headers: &'a HeaderMap) -> Result<&'a str> {
        let mut tokens = headers
            .get_all(header::COOKIE)
            .iter()
            .filter_map(|header| header.to_str().ok())
            .flat_map(|header| header.split(';'))
            .filter_map(|cookie| cookie.trim().split_once('='))
            .filter_map(|(name, token)| (name == self.cookie_name()).then_some(token));
        let token = tokens.next().ok_or(StoreError::Unauthorized)?;
        if tokens.next().is_some() {
            return Err(StoreError::Unauthorized);
        }
        Ok(token)
    }

    /// Formats a cookie shared by login and logout, scoped to this relay host.
    fn session_cookie(&self, token: &str, seconds: i64) -> HeaderValue {
        let secure = if self.secure { "; Secure" } else { "" };
        HeaderValue::from_str(&format!(
            "{}={token}; Path=/; Max-Age={seconds}; HttpOnly; SameSite=Strict{secure}",
            self.cookie_name()
        ))
        .expect("cookie with an encoded credential")
    }
}

impl RateWindow {
    /// Bounds each class of public request with a fixed one-minute window.
    fn record(&mut self, now: i64, maximum: u32) -> Result<()> {
        let interval = now / 60;
        if self.interval != interval {
            self.interval = interval;
            self.count = 0;
        }
        if self.count >= maximum {
            return Err(StoreError::Busy);
        }
        self.count += 1;
        Ok(())
    }
}

impl IntoResponse for StoreError {
    fn into_response(self) -> Response {
        let (status, message) = match &self {
            Self::Unauthorized => (StatusCode::UNAUTHORIZED, "Authentication required."),
            Self::Missing => (
                StatusCode::NOT_FOUND,
                "The requested resource is unavailable.",
            ),
            Self::Invalid(message) => (StatusCode::BAD_REQUEST, *message),
            Self::Busy => (
                StatusCode::TOO_MANY_REQUESTS,
                "Too many requests. Try again shortly.",
            ),
            Self::Offline => (
                StatusCode::SERVICE_UNAVAILABLE,
                "The paired device is temporarily unavailable.",
            ),
            Self::Upgrade => (
                StatusCode::CONFLICT,
                "Update OpenCodexUI to read conversations on this device.",
            ),
            Self::TooLarge => (
                StatusCode::PAYLOAD_TOO_LARGE,
                "The conversation page exceeds the relay limit.",
            ),
            _ => {
                eprintln!("Relay operation failed: {self}");
                (StatusCode::INTERNAL_SERVER_ERROR, "Relay operation failed.")
            }
        };
        (status, Json(json!({"message":message}))).into_response()
    }
}

/// Signs in with a locally provisioned account and issues its browser session.
async fn login(
    State(relay): State<Relay>,
    headers: HeaderMap,
    Json(body): Json<Login>,
) -> Result<Response> {
    relay.require_origin(&headers)?;
    let now = unix_time();
    let mut registry = relay.registry()?;
    registry.login.record(now, 60)?;
    let token = registry.store.login(&body.name, &body.access_key, now)?;
    Ok((
        StatusCode::NO_CONTENT,
        [(
            header::SET_COOKIE,
            relay.session_cookie(&token, SESSION_SECONDS),
        )],
    )
        .into_response())
}

/// Invalidates the supplied session and clears its browser cookie.
async fn logout(State(relay): State<Relay>, headers: HeaderMap) -> Result<Response> {
    relay.require_origin(&headers)?;
    let token = relay.session_token(&headers)?;
    relay.registry()?.store.logout(token)?;
    Ok((
        StatusCode::NO_CONTENT,
        [(header::SET_COOKIE, relay.session_cookie("", 0))],
    )
        .into_response())
}

/// Reports instance presence to the signed-in owner.
async fn instances(State(relay): State<Relay>, headers: HeaderMap) -> Result<Json<Vec<Instance>>> {
    let registry = relay.registry()?;
    let (owner, _) = registry
        .store
        .session(relay.session_token(&headers)?, unix_time())?;
    let instances = registry
        .store
        .instances(owner)?
        .into_iter()
        .map(|device| {
            let online = registry.presence.is_online(&device.id);
            let chat_available = registry.presence.supports_chat(&device.id);
            Instance {
                device,
                online,
                chat_available,
            }
        })
        .collect();
    Ok(Json(instances))
}

/// Revokes a device selected by its authenticated account owner.
async fn revoke(
    State(relay): State<Relay>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<StatusCode> {
    relay.require_origin(&headers)?;
    let mut registry = relay.registry()?;
    let (owner, _) = registry
        .store
        .session(relay.session_token(&headers)?, unix_time())?;
    registry.store.revoke(&id, Some(owner))?;
    registry.presence.revoke(&id);
    Ok(StatusCode::NO_CONTENT)
}

/// Shows the pending device name before the user authorizes the pairing.
async fn preview_pairing(
    State(relay): State<Relay>,
    headers: HeaderMap,
    Json(body): Json<PairingCode>,
) -> Result<Json<serde_json::Value>> {
    relay.require_origin(&headers)?;
    let now = unix_time();
    let mut registry = relay.registry()?;
    registry
        .store
        .session(relay.session_token(&headers)?, now)?;
    registry.code_attempts.record(now, 40)?;
    Ok(Json(
        json!({"label":registry.store.pairing_label(&body.user_code, now)?}),
    ))
}

/// Associates a valid pending code with the current browser account.
async fn approve(
    State(relay): State<Relay>,
    headers: HeaderMap,
    Json(body): Json<PairingCode>,
) -> Result<StatusCode> {
    relay.require_origin(&headers)?;
    let now = unix_time();
    let mut registry = relay.registry()?;
    let (owner, _) = registry
        .store
        .session(relay.session_token(&headers)?, now)?;
    registry.code_attempts.record(now, 40)?;
    registry
        .store
        .approve_pairing(owner, &body.user_code, now)?;
    Ok(StatusCode::NO_CONTENT)
}

/// Issues the short user code and private registration credential to the daemon.
async fn start_device(
    State(relay): State<Relay>,
    Json(body): Json<DeviceStart>,
) -> Result<Json<opencodex_remote_protocol::DeviceChallenge>> {
    let now = unix_time();
    let mut registry = relay.registry()?;
    registry.starts.record(now, 40)?;
    Ok(Json(registry.store.start_pairing(&body.label, now)?))
}

/// Returns approval only to the daemon that started the pairing.
async fn device_status(
    State(relay): State<Relay>,
    Json(body): Json<DeviceCheck>,
) -> Result<Json<opencodex_remote_protocol::DeviceStatus>> {
    let now = unix_time();
    let mut registry = relay.registry()?;
    registry.device_requests.record(now, 3000)?;
    Ok(Json(registry.store.pairing_status(&body.device_code, now)?))
}

/// Binds the independent connection credential after the desktop confirms the account.
async fn activate_device(
    State(relay): State<Relay>,
    Json(body): Json<DeviceActivate>,
) -> Result<Json<DeviceBinding>> {
    let now = unix_time();
    let mut registry = relay.registry()?;
    registry.device_requests.record(now, 3000)?;
    Ok(Json(registry.store.activate(&body, now)?))
}

/// Removes a device pairing using that device's credential.
async fn unpair_device(State(relay): State<Relay>, headers: HeaderMap) -> Result<StatusCode> {
    let mut registry = relay.registry()?;
    let token = bearer(&headers)?;
    let id = match registry.store.instance_id(token) {
        Ok(id) => id,
        Err(StoreError::Unauthorized) if valid_token(token) => return Ok(StatusCode::NO_CONTENT),
        Err(error) => return Err(error),
    };
    registry.store.revoke(&id, None)?;
    registry.presence.revoke(&id);
    Ok(StatusCode::NO_CONTENT)
}

/// Admits only paired daemon connections and fences registration against revocation.
async fn connect_device(
    State(relay): State<Relay>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Result<Response> {
    let token = bearer(&headers)?.to_owned();
    let id = relay.registry()?.store.instance_id(&token)?;
    let chat = headers
        .get(CHAT_VERSION_HEADER)
        .is_some_and(|value| value == CHAT_VERSION);
    let command_details = headers
        .get(COMMAND_DETAILS_HEADER)
        .is_some_and(|value| value == COMMAND_DETAILS_VERSION);
    let limit = if chat { MAX_CHAT_FRAME } else { MAX_FRAME_SIZE };
    Ok(ws
        .max_message_size(limit)
        .max_frame_size(limit)
        .on_upgrade(move |socket| async move {
            let connection = (|| {
                let mut registry = relay.registry()?;
                registry.store.instance_id(&token)?;
                Ok::<_, StoreError>(registry.presence.connected(&id, chat, command_details))
            })();
            if let Ok(connection) = connection {
                let generation = connection.generation;
                presence::maintain(socket, connection).await;
                if let Ok(mut registry) = relay.registry() {
                    registry.presence.disconnected(&id, generation);
                }
            }
        }))
}

/// Reads the daemon credential exclusively from its authorization header.
fn bearer(headers: &HeaderMap) -> Result<&str> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|header| header.to_str().ok())
        .and_then(|header| header.strip_prefix("Bearer "))
        .ok_or(StoreError::Unauthorized)
}

/// Limits rendering to the relay's assets and keeps account data out of shared caches.
async fn protect_response(mut response: Response) -> Response {
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CONTENT_POLICY),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    response
}

/// Serves the single page used to enroll and inspect devices.
async fn index() -> axum::response::Html<&'static str> {
    axum::response::Html(include_str!("../../../apps/remote-web/index.html"))
}

/// Serves the pairing page's same-origin behavior.
async fn script() -> impl IntoResponse {
    javascript(include_str!("../../../apps/remote-web/app.js"))
}

/// Serves the shared Markdown bundle or the Cargo-only plain text formatter.
async fn reader_format() -> impl IntoResponse {
    javascript(include_str!(concat!(env!("OUT_DIR"), "/reader-format.js")))
}

/// Serves same-origin modules without allowing content-type sniffing.
fn javascript(source: &'static str) -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
        source,
    )
}

/// Serves the pairing page's mobile layout.
async fn styles() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
        include_str!("../../../apps/remote-web/styles.css"),
    )
}
