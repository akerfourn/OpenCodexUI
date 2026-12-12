use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::thread::{self, JoinHandle};
use std::{fmt, io};

use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};

use crate::cache_profile::{self, BUSY_TIMEOUT};
use crate::{application_catalog, project_groups, project_tasks};

const CAPACITY: usize = 16;

/// Preserves validation messages and errors returned by SQLite.
#[derive(Debug)]
pub(crate) enum CacheError {
    Invalid(&'static str),
    Sqlite(rusqlite::Error),
}

impl fmt::Display for CacheError {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(message) => output.write_str(message),
            Self::Sqlite(error) => error.fmt(output),
        }
    }
}

impl From<rusqlite::Error> for CacheError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sqlite(error)
    }
}

/// Routes the SQLite-backed operations owned by Rust.
pub(crate) enum Operation {
    Tasks(project_tasks::Operation),
    Groups(project_groups::Operation),
    Projects,
    PublishCatalog,
    Sources,
    ObserveNativeTurn,
}

impl Operation {
    /// Looks up a request supported by the native cache.
    pub fn for_request(method: &str) -> Option<Self> {
        if method == "projects.list" {
            return Some(Self::Projects);
        }
        project_tasks::Operation::for_request(method)
            .map(Self::Tasks)
            .or_else(|| project_groups::Operation::for_request(method).map(Self::Groups))
    }

    /// Returns the existing degraded response when the desktop cache is unavailable.
    pub fn without_cache(&self) -> Result<Value, CacheError> {
        match self {
            Self::Tasks(operation) => operation.without_cache(),
            Self::Groups(operation) => operation.without_cache(),
            Self::Projects => Ok(json!([])),
            Self::PublishCatalog => Ok(json!(false)),
            Self::Sources => Ok(Value::Null),
            Self::ObserveNativeTurn => Ok(Value::Null),
        }
    }

    /// Runs one cache operation on the ordered connection.
    fn execute(self, database: &mut Connection, params: &Value) -> Result<Value, CacheError> {
        match self {
            Self::Tasks(operation) => operation.execute(database, params),
            Self::Groups(operation) => operation.execute(database, params),
            Self::Projects => Ok(application_catalog::refresh_projects(database)),
            Self::Sources => Ok(application_catalog::source_records(database)?),
            Self::ObserveNativeTurn => {
                crate::native_workspace::observe(database, &params["event"])?;
                // Older Codex versions can emit the terminal status without a complete item list.
                if params["event"]["type"] == "turn.completed"
                    && params["turn"]["items"]
                        .as_array()
                        .is_some_and(|items| !items.is_empty())
                    && let Err(error) = crate::native_profile::save_turns(
                        database,
                        params["event"]["threadId"].as_str().unwrap_or_default(),
                        params["event"]["sourceId"].as_str().unwrap_or_default(),
                        std::slice::from_ref(&params["turn"]),
                    )
                {
                    eprintln!("Unable to save the completed native turn: {error}");
                }
                Ok(Value::Null)
            }
            Self::PublishCatalog => {
                let projects = application_catalog::refresh_projects(database);
                let groups = project_groups::Operation::List.execute(database, params)?;
                Ok(json!({ "projects": projects, "groups": groups }))
            }
        }
    }
}

struct Request {
    id: u64,
    operation: Operation,
    params: Value,
}

/// Serializes cache requests off the daemon's application protocol loop.
pub(crate) struct CacheQueue {
    requests: SyncSender<Request>,
    stopping: Arc<AtomicBool>,
}

impl CacheQueue {
    /// Opens the shared database lazily and preserves request order on one connection.
    pub fn start(
        database_path: PathBuf,
        mut respond: impl FnMut(u64, Value, Result<Value, CacheError>) -> bool + Send + 'static,
    ) -> io::Result<(Self, JoinHandle<()>)> {
        let (requests, queued) = mpsc::sync_channel::<Request>(CAPACITY);
        let stopping = Arc::new(AtomicBool::new(false));
        let worker_stopping = Arc::clone(&stopping);
        let worker = thread::Builder::new()
            .name("application-cache".into())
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

    /// Queues a request without blocking chat events when another process holds a write lock.
    pub fn submit(&self, id: u64, operation: Operation, params: Value) -> Result<(), &'static str> {
        self.requests
            .try_send(Request {
                id,
                operation,
                params,
            })
            .map_err(|error| match error {
                TrySendError::Full(_) => "The application cache queue is full.",
                TrySendError::Disconnected(_) => "The application cache is unavailable.",
            })
    }
}

impl Drop for CacheQueue {
    /// Lets an active transaction settle and discards requests still queued after disconnect.
    fn drop(&mut self) {
        self.stopping.store(true, Ordering::Release);
    }
}

/// Reuses the connection after the daemon has verified or prepared the profile.
fn execute(
    connection: &mut Option<Connection>,
    database_path: &Path,
    operation: Operation,
    params: &Value,
) -> Result<Value, CacheError> {
    let database = match connection {
        Some(database) => database,
        None => connection.insert(open_cache(database_path)?),
    };
    operation.execute(database, params)
}

/// Opens only the existing database and follows its journal policy.
fn open_cache(path: &Path) -> rusqlite::Result<Connection> {
    let database = cache_profile::open(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    database.busy_timeout(BUSY_TIMEOUT)?;
    database.pragma_update(None, "foreign_keys", "ON")?;
    Ok(database)
}
