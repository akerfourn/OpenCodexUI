use std::io::{self, Read};
use std::net::{Ipv4Addr, Shutdown, SocketAddrV4, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use super::http::{self, MAX_HEADER_BYTES, Status};
use super::{Registry, resolve};

const WORKERS: usize = 4;
const MAX_WAITING: usize = 32;
const HEADER_TIMEOUT: Duration = Duration::from_secs(10);
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const ACCEPT_INTERVAL: Duration = Duration::from_millis(20);

/// Owns the listener and bounds pending sockets, source reads and shutdown work.
pub(super) struct Listener {
    origin: String,
    stopping: Arc<AtomicBool>,
    active: Vec<Arc<Mutex<Option<TcpStream>>>>,
    accept: Option<JoinHandle<()>>,
    workers: Vec<JoinHandle<()>>,
}

impl Listener {
    /// Binds an ephemeral IPv4 loopback address and starts a fixed number of readers.
    pub fn start(registry: Arc<Mutex<Registry>>) -> io::Result<Self> {
        let socket = TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))?;
        socket.set_nonblocking(true)?;
        let address = socket.local_addr()?.to_string();
        let (sender, queue) = mpsc::sync_channel(MAX_WAITING);
        let queue = Arc::new(Mutex::new(queue));
        let mut listener = Self {
            origin: format!("http://{address}"),
            stopping: Arc::default(),
            active: (0..WORKERS).map(|_| Arc::default()).collect(),
            accept: None,
            workers: Vec::with_capacity(WORKERS),
        };
        let stopping = listener.stopping.clone();
        listener.accept = Some(
            thread::Builder::new()
                .name("preview-listener".into())
                .spawn(move || accept(socket, sender, &stopping))?,
        );
        for active in &listener.active {
            let worker = Worker {
                stopping: listener.stopping.clone(),
                active: active.clone(),
                queue: queue.clone(),
                registry: registry.clone(),
                origin: listener.origin.clone(),
                host: address.clone(),
            };
            listener.workers.push(
                thread::Builder::new()
                    .name("preview-reader".into())
                    .spawn(move || worker.run())?,
            );
        }
        Ok(listener)
    }

    /// Reports the only destination issued in viewer capabilities.
    pub fn origin(&self) -> &str {
        &self.origin
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.stopping.store(true, Ordering::Release);
        for active in &self.active {
            if let Some(stream) = active.lock().unwrap().as_ref() {
                let _ = stream.shutdown(Shutdown::Both);
            }
        }
        if let Some(accept) = self.accept.take() {
            let _ = accept.join();
        }
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }
}

/// Queues a bounded number of browser requests without allowing a full queue to stall shutdown.
fn accept(socket: TcpListener, queue: mpsc::SyncSender<TcpStream>, stopping: &AtomicBool) {
    while !stopping.load(Ordering::Acquire) {
        match socket.accept() {
            Ok((stream, _)) => match queue.try_send(stream) {
                Ok(()) => (),
                Err(mpsc::TrySendError::Full(stream)) => {
                    if stream.set_nonblocking(true).is_ok() {
                        let _ = Status::Busy.write(stream);
                    }
                }
                Err(mpsc::TrySendError::Disconnected(_)) => break,
            },
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(ACCEPT_INTERVAL)
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => {
                eprintln!("HTML preview listener failed: {error}");
                break;
            }
        }
    }
}

struct Worker {
    stopping: Arc<AtomicBool>,
    active: Arc<Mutex<Option<TcpStream>>>,
    queue: Arc<Mutex<mpsc::Receiver<TcpStream>>>,
    registry: Arc<Mutex<Registry>>,
    origin: String,
    host: String,
}

impl Worker {
    /// Processes one socket at a time and makes its blocking I/O interruptible at shutdown.
    fn run(&self) {
        loop {
            let Ok(mut stream) = self.queue.lock().unwrap().recv() else {
                break;
            };
            {
                let mut active = self.active.lock().unwrap();
                if self.stopping.load(Ordering::Acquire) {
                    break;
                }
                let Ok(socket) = stream.try_clone() else {
                    continue;
                };
                *active = Some(socket);
            }
            if stream.set_nonblocking(false).is_ok()
                && stream.set_write_timeout(Some(WRITE_TIMEOUT)).is_ok()
            {
                self.respond(&mut stream);
            }
            *self.active.lock().unwrap() = None;
        }
    }

    /// Reads only the request headers, then resolves the capability before writing bytes.
    fn respond(&self, stream: &mut TcpStream) {
        let result = read_headers(stream).and_then(|headers| {
            let request = http::parse(&headers, &self.host)?;
            let asset = resolve(&self.registry, request.id, &request.path)?;
            // A client that closed its socket does not need a second response.
            let _ = http::write_asset(&mut *stream, &self.origin, &request, &asset);
            Ok(())
        });
        if let Err(status) = result {
            let _ = status.write(stream);
        }
    }
}

/// Caps both bytes and total time before any source operation can run.
fn read_headers(stream: &mut TcpStream) -> Result<Vec<u8>, Status> {
    let deadline = Instant::now() + HEADER_TIMEOUT;
    let mut headers = Vec::new();
    let mut buffer = [0; 4096];
    while headers.len() < MAX_HEADER_BYTES {
        let timeout = deadline.saturating_duration_since(Instant::now());
        if timeout.is_zero() {
            break;
        }
        stream.set_read_timeout(Some(timeout))?;
        let remaining = (MAX_HEADER_BYTES - headers.len()).min(buffer.len());
        let received = stream
            .read(&mut buffer[..remaining])
            .map_err(|_| Status::BadRequest)?;
        if received == 0 {
            break;
        }
        let search = headers.len().saturating_sub(3);
        headers.extend_from_slice(&buffer[..received]);
        if headers[search..]
            .windows(4)
            .any(|bytes| bytes == b"\r\n\r\n")
        {
            return Ok(headers);
        }
    }
    Err(Status::BadRequest)
}
