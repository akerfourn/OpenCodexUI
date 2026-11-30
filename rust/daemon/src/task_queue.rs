use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags};
use serde_json::Value;

use crate::project_tasks::{Operation, TaskError};

const CAPACITY: usize = 16;
const BUSY_TIMEOUT: Duration = Duration::from_secs(2);

struct Request {
    id: u64,
    operation: Operation,
    params: Value,
}

/// Serializes task requests off the daemon's application protocol loop.
pub(crate) struct TaskQueue {
    requests: SyncSender<Request>,
    stopping: Arc<AtomicBool>,
}

impl TaskQueue {
    /// Opens the shared database lazily and preserves request order on one connection.
    pub fn start(
        database_path: PathBuf,
        mut respond: impl FnMut(u64, Value, Result<Value, TaskError>) -> bool + Send + 'static,
    ) -> io::Result<(Self, JoinHandle<()>)> {
        let (requests, queued) = mpsc::sync_channel::<Request>(CAPACITY);
        let stopping = Arc::new(AtomicBool::new(false));
        let worker_stopping = Arc::clone(&stopping);
        let worker = thread::Builder::new()
            .name("project-tasks".into())
            .spawn(move || {
                let mut connection = None;
                while let Ok(request) = queued.recv() {
                    if worker_stopping.load(Ordering::Acquire) {
                        break;
                    }
                    let result = execute(
                        &mut connection,
                        &database_path,
                        request.operation,
                        &request.params,
                    );
                    if !respond(request.id, request.params, result) {
                        break;
                    }
                }
            })?;
        Ok((Self { requests, stopping }, worker))
    }

    /// Queues a task without blocking chat events when another process holds a write lock.
    pub fn submit(&self, id: u64, operation: Operation, params: Value) -> Result<(), &'static str> {
        self.requests
            .try_send(Request {
                id,
                operation,
                params,
            })
            .map_err(|error| match error {
                TrySendError::Full(_) => "The project task queue is full.",
                TrySendError::Disconnected(_) => "The project task service is unavailable.",
            })
    }
}

impl Drop for TaskQueue {
    /// Lets an active transaction settle and discards tasks still queued after disconnect.
    fn drop(&mut self) {
        self.stopping.store(true, Ordering::Release);
    }
}

/// Reuses the connection once the compatibility worker has finished its migrations.
fn execute(
    connection: &mut Option<Connection>,
    database_path: &Path,
    operation: Operation,
    params: &Value,
) -> Result<Value, TaskError> {
    let database = match connection {
        Some(database) => database,
        None => connection.insert(open_cache(database_path)?),
    };
    operation.execute(database, params)
}

/// Opens only the existing database and follows its journal policy.
fn open_cache(path: &Path) -> rusqlite::Result<Connection> {
    let database = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    database.busy_timeout(BUSY_TIMEOUT)?;
    database.pragma_update(None, "foreign_keys", "ON")?;
    Ok(database)
}
