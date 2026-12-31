use std::collections::BTreeMap;
use std::time::Duration;

use axum::extract::ws::{CloseFrame, Message, WebSocket};
use opencodex_remote_protocol::{READY, REPLACED, REVOKED};
use tokio::sync::oneshot;
use tokio::time::{Instant, interval, timeout};
use uuid::Uuid;

const HEARTBEAT: Duration = Duration::from_secs(15);
const MAX_SILENCE: Duration = Duration::from_secs(40);
const WRITE_TIMEOUT: Duration = Duration::from_secs(4);

/// In-memory registry of the active socket for each paired device.
#[derive(Default)]
pub struct Presence(BTreeMap<String, Socket>);

struct Socket {
    generation: Uuid,
    close: oneshot::Sender<u16>,
}

impl Presence {
    /// Marks a device online and closes any older socket for the same credential.
    pub fn connected(&mut self, id: &str) -> (Uuid, oneshot::Receiver<u16>) {
        let generation = Uuid::new_v4();
        let (close, receiver) = oneshot::channel();
        if let Some(previous) = self.0.insert(id.to_owned(), Socket { generation, close }) {
            let _ = previous.close.send(REPLACED);
        }
        (generation, receiver)
    }

    /// An older connection closing cannot mark its replacement offline.
    pub fn disconnected(&mut self, id: &str, generation: Uuid) {
        if self
            .0
            .get(id)
            .is_some_and(|socket| socket.generation == generation)
        {
            self.0.remove(id);
        }
    }

    /// Removes presence and closes the socket as part of the revocation.
    pub fn revoke(&mut self, id: &str) {
        if let Some(socket) = self.0.remove(id) {
            let _ = socket.close.send(REVOKED);
        }
    }

    /// Reads the server's view of an active authenticated connection.
    pub fn is_online(&self, id: &str) -> bool {
        self.0.contains_key(id)
    }
}

/// Keeps the authenticated connection alive with bounded writes and idle detection.
pub async fn maintain(mut socket: WebSocket, mut close: oneshot::Receiver<u16>) {
    if !write(&mut socket, Message::Text(READY.into())).await {
        return;
    }
    let mut heartbeat = interval(HEARTBEAT);
    let mut last_pong = Instant::now();
    loop {
        tokio::select! {
            biased;
            result = &mut close => {
                if let Ok(code) = result {
                    write(&mut socket, Message::Close(Some(CloseFrame {
                        code, reason: "".into(),
                    }))).await;
                }
                return;
            }
            _ = heartbeat.tick() => {
                if last_pong.elapsed() >= MAX_SILENCE || !write(&mut socket, Message::Ping(Default::default())).await {
                    return;
                }
            }
            frame = socket.recv() => match frame {
                Some(Ok(Message::Pong(_))) => last_pong = Instant::now(),
                Some(Ok(Message::Ping(_))) => {}
                _ => return,
            },
        }
    }
}

/// Stops a stalled peer from occupying an active write indefinitely.
async fn write(socket: &mut WebSocket, message: Message) -> bool {
    matches!(
        timeout(WRITE_TIMEOUT, socket.send(message)).await,
        Ok(Ok(()))
    )
}
