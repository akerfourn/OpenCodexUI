use std::collections::BTreeMap;
use std::time::Duration;

use axum::extract::ws::{CloseFrame, Message, WebSocket};
use opencodex_remote_protocol::{
    CHAT_TIMEOUT_SECONDS, ChatOutcome, ChatRead, ChatReply, ChatRequest, READY, REPLACED, REVOKED,
};
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, interval, sleep_until, timeout};
use uuid::Uuid;

use crate::store::{Result, StoreError};

const HEARTBEAT: Duration = Duration::from_secs(15);
const MAX_SILENCE: Duration = Duration::from_secs(40);
const WRITE_TIMEOUT: Duration = Duration::from_secs(4);
const READ_QUEUE: usize = 4;

/// In-memory registry of the active socket for each paired device.
#[derive(Default)]
pub struct Presence(BTreeMap<String, Socket>);

struct Socket {
    generation: Uuid,
    close: oneshot::Sender<u16>,
    reads: Option<mpsc::Sender<ReadJob>>,
    command_details: bool,
}

pub struct DeviceSocket {
    pub generation: Uuid,
    close: oneshot::Receiver<u16>,
    reads: mpsc::Receiver<ReadJob>,
}

struct ReadJob {
    read: ChatRead,
    reply: oneshot::Sender<ChatOutcome>,
}

struct Pending {
    id: u64,
    deadline: Instant,
    reply: oneshot::Sender<ChatOutcome>,
}

impl Presence {
    /// Marks a device online and closes any older socket for the same credential.
    pub fn connected(&mut self, id: &str, chat: bool, command_details: bool) -> DeviceSocket {
        let generation = Uuid::new_v4();
        let (close, closed) = oneshot::channel();
        let (sender, reads) = mpsc::channel(READ_QUEUE);
        let socket = Socket {
            generation,
            close,
            reads: chat.then_some(sender),
            command_details,
        };
        if let Some(previous) = self.0.insert(id.to_owned(), socket) {
            let _ = previous.close.send(REPLACED);
        }
        DeviceSocket {
            generation,
            close: closed,
            reads,
        }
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

    /// Indicates support for the negotiated read protocol on the active socket.
    pub fn supports_chat(&self, id: &str) -> bool {
        self.0.get(id).is_some_and(|socket| socket.reads.is_some())
    }

    /// Queues a read against exactly one connection, with bounded admission.
    pub fn read(&self, id: &str, read: ChatRead) -> Result<(Uuid, oneshot::Receiver<ChatOutcome>)> {
        let socket = self.0.get(id).ok_or(StoreError::Offline)?;
        let reads = socket.reads.as_ref().ok_or(StoreError::Upgrade)?;
        if matches!(&read, ChatRead::CommandDetails { .. }) && !socket.command_details {
            return Err(StoreError::Upgrade);
        }
        let (reply, result) = oneshot::channel();
        reads
            .try_send(ReadJob { read, reply })
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => StoreError::Busy,
                mpsc::error::TrySendError::Closed(_) => StoreError::Offline,
            })?;
        Ok((socket.generation, result))
    }

    /// Fences replies from sockets that were closed or replaced during a read.
    pub fn is_current(&self, id: &str, generation: Uuid) -> bool {
        self.0
            .get(id)
            .is_some_and(|socket| socket.generation == generation)
    }
}

/// Keeps the authenticated connection alive with bounded writes and idle detection.
pub async fn maintain(mut socket: WebSocket, mut device: DeviceSocket) {
    if !write(&mut socket, Message::Text(READY.into())).await {
        return;
    }
    let mut heartbeat = interval(HEARTBEAT);
    let mut last_pong = Instant::now();
    let mut pending: Option<Pending> = None;
    let mut next_id = 0;
    loop {
        let deadline = pending.as_ref().map(|read| read.deadline);
        tokio::select! {
            biased;
            result = &mut device.close => {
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
            _ = expire(deadline) => return,
            Some(job) = device.reads.recv(), if pending.is_none() => {
                if job.reply.is_closed() {
                    continue;
                }
                next_id += 1;
                let request = ChatRequest { id: next_id, read: job.read };
                let Ok(payload) = serde_json::to_string(&request) else { return };
                if !write(&mut socket, Message::Text(payload.into())).await {
                    return;
                }
                pending = Some(Pending {
                    id: next_id, reply: job.reply,
                    deadline: Instant::now() + Duration::from_secs(CHAT_TIMEOUT_SECONDS),
                });
            }
            frame = socket.recv() => match frame {
                Some(Ok(Message::Pong(_))) => last_pong = Instant::now(),
                Some(Ok(Message::Ping(_))) => {}
                Some(Ok(Message::Text(text))) => {
                    let Some(read) = pending.take() else { return };
                    let Ok(reply) = serde_json::from_str::<ChatReply>(&text) else { return };
                    if reply.id != read.id {
                        return;
                    }
                    let _ = read.reply.send(reply.outcome);
                }
                _ => return,
            },
        }
    }
}

/// Waits only while a device has a read to answer.
async fn expire(deadline: Option<Instant>) {
    if let Some(deadline) = deadline {
        sleep_until(deadline).await;
    } else {
        std::future::pending::<()>().await;
    }
}

/// Stops a stalled peer from occupying an active write indefinitely.
async fn write(socket: &mut WebSocket, message: Message) -> bool {
    matches!(
        timeout(WRITE_TIMEOUT, socket.send(message)).await,
        Ok(Ok(()))
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_old_chat_socket_should_keep_reading_without_accepting_command_details() {
        let mut presence = Presence::default();
        let mut older = presence.connected("device", true, false);
        let details = ChatRead::CommandDetails {
            project_id: "project".into(),
            thread_id: "thread".into(),
            turn_id: "turn".into(),
            item_id: "command".into(),
        };

        assert!(matches!(
            presence.read("device", details),
            Err(StoreError::Upgrade)
        ));
        assert!(presence.read("device", ChatRead::Projects).is_ok());
        assert!(matches!(
            older.reads.try_recv().unwrap().read,
            ChatRead::Projects
        ));
    }
}
