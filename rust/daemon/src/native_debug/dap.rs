use std::collections::BTreeMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const HEADER_LIMIT: usize = 8192;
const BODY_LIMIT: usize = 8 * 1024 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const WRITE_TIMEOUT: Duration = Duration::from_secs(2);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

type Pending = BTreeMap<u64, Sender<io::Result<Value>>>;

/// A framed DAP connection on the local adapter's loopback listener.
pub(super) struct Connection {
    writer: Mutex<TcpStream>,
    pending: Mutex<Pending>,
    sequence: AtomicU64,
    closed: AtomicBool,
}

/// The transport resolves replies. The owning session decides how to handle these messages.
pub(super) enum Notice {
    Event(Value),
    Request(Value),
    Closed(io::Error),
}

/// Correlates a request even when its caller must finish an adapter handshake first.
pub(super) struct Reply {
    sequence: u64,
    command: &'static str,
    deadline: Instant,
    receiver: Receiver<io::Result<Value>>,
    connection: Arc<Connection>,
}

impl Connection {
    /// Connects only to the loopback address advertised by the owned adapter.
    pub fn connect(port: u16, notice: impl Fn(Notice) + Send + 'static) -> io::Result<Arc<Self>> {
        let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        let stream = TcpStream::connect_timeout(&address, CONNECT_TIMEOUT)?;
        stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
        stream.set_nodelay(true)?;
        let writer = stream.try_clone()?;
        let connection = Arc::new(Self {
            writer: Mutex::new(writer),
            pending: Mutex::new(BTreeMap::new()),
            sequence: AtomicU64::new(0),
            closed: AtomicBool::new(false),
        });
        let reader = connection.clone();
        thread::Builder::new()
            .name("debugger-dap".into())
            .spawn(move || {
                let error = reader
                    .receive(BufReader::new(stream), &notice)
                    .err()
                    .unwrap_or_else(disconnected);
                if reader.finish() {
                    notice(Notice::Closed(error));
                }
            })?;
        Ok(connection)
    }

    /// Issues an RPC and waits for its own response while the socket continues processing events.
    pub fn call(self: &Arc<Self>, command: &'static str, arguments: Value) -> io::Result<Value> {
        self.request(command, arguments, REQUEST_TIMEOUT)?.wait()
    }

    /// Starts launch and disconnect RPCs before waiting on a different channel or handshake.
    pub fn request(
        self: &Arc<Self>,
        command: &'static str,
        arguments: Value,
        timeout: Duration,
    ) -> io::Result<Reply> {
        let sequence = self.next_id();
        let (sender, receiver) = mpsc::channel();
        {
            let mut pending = self.pending.lock().unwrap();
            if self.closed.load(Ordering::Acquire) {
                return Err(disconnected());
            }
            pending.insert(sequence, sender);
        }
        let reply = Reply {
            sequence,
            command,
            deadline: Instant::now() + timeout,
            receiver,
            connection: self.clone(),
        };
        self.send(
            &json!({"seq":sequence,"type":"request","command":command,"arguments":arguments}),
        )?;
        Ok(reply)
    }

    /// Answers an adapter reverse request using its original sequence and command.
    pub fn respond(&self, request: &Value, result: io::Result<()>) -> io::Result<()> {
        let mut reply = json!({"seq":self.next_id(),"type":"response","request_seq":request["seq"],
            "command":request["command"],"success":result.is_ok()});
        match result {
            Ok(()) => reply["body"] = json!({}),
            Err(error) => reply["message"] = json!(error.to_string()),
        }
        self.send(&reply)
    }

    /// Wakes every caller and prevents new writes during session teardown.
    pub fn close(&self) {
        self.finish();
    }

    /// Allocates independent message sequences for each DAP channel.
    fn next_id(&self) -> u64 {
        self.sequence.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Writes and bounds one complete UTF-8 frame with serialized socket access.
    fn send(&self, message: &Value) -> io::Result<()> {
        let body = serde_json::to_vec(message)?;
        if body.len() > BODY_LIMIT {
            return Err(invalid("Invalid debugger frame length."));
        }
        let mut stream = self.writer.lock().unwrap();
        if self.closed.load(Ordering::Acquire) {
            return Err(disconnected());
        }
        write!(&mut stream, "Content-Length: {}\r\n\r\n", body.len())?;
        stream.write_all(&body)
    }

    /// Correlates responses and sends session events without keeping a pending-map lock held.
    fn receive(&self, mut stream: impl BufRead, notice: &impl Fn(Notice)) -> io::Result<()> {
        while let Some(mut message) = read_frame(&mut stream)? {
            match message["type"].as_str() {
                Some("response") => {
                    let Some(sequence) = message["request_seq"].as_u64() else {
                        continue;
                    };
                    let pending = self.pending.lock().unwrap().remove(&sequence);
                    if let Some(reply) = pending {
                        let result = if message["success"] == true {
                            Ok(message
                                .as_object_mut()
                                .and_then(|object| object.remove("body"))
                                .unwrap_or_else(|| json!({})))
                        } else {
                            Err(io::Error::other(
                                message["message"]
                                    .as_str()
                                    .unwrap_or("Debugger request failed."),
                            ))
                        };
                        let _ = reply.send(result);
                    }
                }
                Some("event") => notice(Notice::Event(message)),
                Some("request") => notice(Notice::Request(message)),
                _ => {}
            }
        }
        Ok(())
    }

    /// Releases the socket and claims the single terminal transition.
    fn finish(&self) -> bool {
        if self.closed.swap(true, Ordering::AcqRel) {
            return false;
        }
        let pending = std::mem::take(&mut *self.pending.lock().unwrap());
        for reply in pending.into_values() {
            let _ = reply.send(Err(disconnected()));
        }
        let _ = self.writer.lock().unwrap().shutdown(Shutdown::Both);
        true
    }
}

impl Reply {
    /// Waits at most the time reserved when the request was first sent.
    pub fn wait(self) -> io::Result<Value> {
        self.wait_for(self.deadline.saturating_duration_since(Instant::now()))?
            .ok_or_else(|| self.timeout())
    }

    /// Lets startup notice an early launch failure while waiting for `initialized`.
    pub fn wait_for(&self, slice: Duration) -> io::Result<Option<Value>> {
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        match self.receiver.recv_timeout(remaining.min(slice)) {
            Ok(result) => result.map(Some),
            Err(RecvTimeoutError::Disconnected) => Err(disconnected()),
            Err(RecvTimeoutError::Timeout) if Instant::now() >= self.deadline => {
                Err(self.timeout())
            }
            Err(RecvTimeoutError::Timeout) => Ok(None),
        }
    }

    /// Identifies the action that expired without retaining its arguments.
    fn timeout(&self) -> io::Error {
        io::Error::new(
            io::ErrorKind::TimedOut,
            format!("Debugger request timed out: {}", self.command),
        )
    }
}

impl Drop for Reply {
    fn drop(&mut self) {
        self.connection
            .pending
            .lock()
            .unwrap()
            .remove(&self.sequence);
    }
}

/// Parses the byte length independently from packet boundaries or the message's Unicode content.
fn read_frame(stream: &mut impl BufRead) -> io::Result<Option<Value>> {
    let mut remaining = HEADER_LIMIT + 4;
    let mut length = None;
    let mut line = Vec::new();
    loop {
        let count = (&mut *stream)
            .take(remaining as u64)
            .read_until(b'\n', &mut line)?;
        if count == 0 && remaining == HEADER_LIMIT + 4 {
            return Ok(None);
        }
        if line == b"\r\n" {
            break;
        }
        if remaining <= count || !line.ends_with(b"\r\n") {
            return Err(invalid("Debugger header too large or incomplete."));
        }
        remaining -= count;
        if let Some((field, value)) = std::str::from_utf8(&line[..line.len() - 2])
            .ok()
            .and_then(|line| line.split_once(':'))
            && field.eq_ignore_ascii_case("Content-Length")
        {
            if length.is_some() {
                return Err(invalid("Invalid debugger frame length."));
            }
            length = value
                .trim()
                .parse::<usize>()
                .ok()
                .filter(|length| (1..=BODY_LIMIT).contains(length));
            if length.is_none() {
                return Err(invalid("Invalid debugger frame length."));
            }
        }
        line.clear();
    }
    let length = length.ok_or_else(|| invalid("Invalid debugger frame length."))?;
    let mut body = vec![0; length];
    stream.read_exact(&mut body)?;
    serde_json::from_slice(&body)
        .map(Some)
        .map_err(io::Error::other)
}

/// Reports an ended channel independently of any stale adapter data.
fn disconnected() -> io::Error {
    io::Error::new(io::ErrorKind::BrokenPipe, "Debugger connection closed.")
}

/// Rejects malformed DAP framing before allocating a message body.
fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_frame_should_count_utf8_bytes_and_keep_the_next_message() {
        let body = "{\"event\":\"arrêt\"}";
        let frames = format!(
            "content-length: {}\r\n\r\n{body}Content-Length: 2\r\n\r\n{{}}",
            body.len()
        );
        let mut source = BufReader::with_capacity(2, frames.as_bytes());

        assert_eq!(
            read_frame(&mut source).unwrap(),
            Some(json!({"event":"arrêt"}))
        );
        assert_eq!(read_frame(&mut source).unwrap(), Some(json!({})));
        assert_eq!(read_frame(&mut source).unwrap(), None);
    }

    #[test]
    fn test_frame_should_reject_an_excessive_or_ambiguous_length_before_reading_the_body() {
        for header in [
            b"Content-Length: 9000000\r\n\r\n".as_slice(),
            b"Content-Length: 2\r\nContent-Length: 4\r\n\r\n",
        ] {
            let error = read_frame(&mut BufReader::new(header)).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert_eq!(error.to_string(), "Invalid debugger frame length.");
        }
    }
}
