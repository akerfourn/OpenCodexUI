use std::io;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use opencodex_remote_protocol::{DEVICE_SOCKET, MAX_FRAME_SIZE, READY, REPLACED, REVOKED};
use tokio::sync::{oneshot, watch};
use tokio::time::{sleep, timeout};
use tokio_tungstenite::connect_async_with_config;
use tokio_tungstenite::tungstenite::{
    Error, Message,
    client::IntoClientRequest,
    http::{HeaderValue, StatusCode, header},
    protocol::WebSocketConfig,
};
use url::Url;

use super::credentials::Credentials;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const READ_TIMEOUT: Duration = Duration::from_secs(45);

/// Visible states of the outbound connection, independent of chat and source readiness.
#[derive(Clone, Copy, PartialEq)]
pub enum Phase {
    Connecting,
    Online,
    Reconnecting,
    Revoked,
    Replaced,
}

impl Phase {
    /// Maps the task's state to the desktop protocol.
    pub fn name(self) -> &'static str {
        match self {
            Self::Connecting => "connecting",
            Self::Online => "online",
            Self::Reconnecting => "reconnecting",
            Self::Revoked => "revoked",
            Self::Replaced => "replaced",
        }
    }
}

/// Owns the I/O thread for one locally enabled connection.
pub struct Connection {
    stop: Option<oneshot::Sender<()>>,
    worker: Option<JoinHandle<()>>,
    phase: watch::Receiver<Phase>,
}

impl Connection {
    /// Starts a private I/O loop so relay latency stays outside the desktop message loop.
    pub fn start(credentials: &Credentials) -> io::Result<Self> {
        let url = websocket_url(&credentials.origin)?;
        let token = credentials.token.clone();
        let (stop, cancelled) = oneshot::channel();
        let (status, phase) = watch::channel(Phase::Connecting);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let worker = thread::Builder::new()
            .name("opencodex-remote-access".into())
            .spawn(move || {
                runtime.block_on(async {
                    tokio::select! {
                        biased;
                        _ = cancelled => {},
                        _ = reconnect(&url, &token, status) => {},
                    }
                });
                runtime.shutdown_timeout(Duration::from_millis(100));
            })?;
        Ok(Self {
            stop: Some(stop),
            worker: Some(worker),
            phase,
        })
    }

    /// Reads connection status without waiting for relay I/O.
    pub fn phase(&self) -> Phase {
        *self.phase.borrow()
    }
}

impl Drop for Connection {
    /// Cancels pending connection attempts and closes any active socket.
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(worker) = self.worker.take()
            && worker.join().is_err()
        {
            eprintln!("Remote access worker stopped unexpectedly.");
        }
    }
}

/// Keeps the same trusted relay origin when selecting the versioned WebSocket endpoint.
fn websocket_url(origin: &Url) -> io::Result<Url> {
    let mut url = origin.join(DEVICE_SOCKET).map_err(io::Error::other)?;
    let scheme = if origin.scheme() == "https" {
        "wss"
    } else {
        "ws"
    };
    url.set_scheme(scheme)
        .map_err(|()| io::Error::other("Invalid relay WebSocket origin."))?;
    Ok(url)
}

/// Retries transient outages with capped backoff and stops on revoked or replaced credentials.
async fn reconnect(url: &Url, token: &str, status: watch::Sender<Phase>) {
    let mut delay = Duration::from_secs(1);
    loop {
        if let Some(terminal) = connect(url, token, &status).await {
            status.send_replace(terminal);
            return;
        }
        if *status.borrow() == Phase::Online {
            delay = Duration::from_secs(1);
        }
        status.send_replace(Phase::Reconnecting);
        sleep(delay).await;
        delay = (delay * 2).min(Duration::from_secs(15));
    }
}

/// Runs a single authenticated connection until the relay closes it or becomes unreachable.
async fn connect(url: &Url, token: &str, status: &watch::Sender<Phase>) -> Option<Phase> {
    let mut request = url.as_str().into_client_request().ok()?;
    let mut authorization = HeaderValue::from_str(&format!("Bearer {token}")).ok()?;
    authorization.set_sensitive(true);
    request
        .headers_mut()
        .insert(header::AUTHORIZATION, authorization);
    let config = WebSocketConfig::default()
        .max_message_size(Some(MAX_FRAME_SIZE))
        .max_frame_size(Some(MAX_FRAME_SIZE));
    let result = timeout(
        CONNECT_TIMEOUT,
        connect_async_with_config(request, Some(config), false),
    )
    .await;
    let mut socket = match result {
        Ok(Ok((socket, _))) => socket,
        Ok(Err(Error::Http(reply))) if reply.status() == StatusCode::UNAUTHORIZED => {
            return Some(Phase::Revoked);
        }
        _ => return None,
    };
    match timeout(CONNECT_TIMEOUT, socket.next()).await {
        Ok(Some(Ok(Message::Text(ready)))) if ready.as_str() == READY => {
            status.send_replace(Phase::Online)
        }
        _ => return None,
    };
    while let Ok(Some(Ok(message))) = timeout(READ_TIMEOUT, socket.next()).await {
        match message {
            Message::Close(frame) => {
                return match frame.map(|frame| u16::from(frame.code)) {
                    Some(REVOKED) => Some(Phase::Revoked),
                    Some(REPLACED) => Some(Phase::Replaced),
                    _ => None,
                };
            }
            Message::Ping(_) => {
                if !matches!(timeout(CONNECT_TIMEOUT, socket.flush()).await, Ok(Ok(()))) {
                    return None;
                }
            }
            Message::Pong(_) => {}
            _ => return None,
        }
    }
    None
}
