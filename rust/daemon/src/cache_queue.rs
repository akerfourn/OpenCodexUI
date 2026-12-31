use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::thread::{self, JoinHandle};
use std::{fmt, io};

use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};

use crate::cache_profile::{self, BUSY_TIMEOUT};
use crate::native_logs;
use crate::{
    application_catalog, message_rendering, project_command_groups, project_commands,
    project_entries, project_goals, project_groups, project_rules, project_statistics,
    project_tasks,
};

const CAPACITY: usize = 16;

/// Preserves validation messages and errors returned by SQLite.
#[derive(Debug)]
pub(crate) enum CacheError {
    Invalid(&'static str),
    Io(io::Error),
    Sqlite(rusqlite::Error),
}

impl fmt::Display for CacheError {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(message) => output.write_str(message),
            Self::Io(error) => error.fmt(output),
            Self::Sqlite(error) => error.fmt(output),
        }
    }
}

impl std::error::Error for CacheError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Invalid(_) => None,
            Self::Io(error) => Some(error),
            Self::Sqlite(error) => Some(error),
        }
    }
}

impl From<io::Error> for CacheError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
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
    Commands(project_commands::Operation),
    CommandGroups(project_command_groups::Operation),
    Rules(project_rules::Operation),
    Groups(project_groups::Operation),
    ProjectEntries(project_entries::Operation),
    ProjectGoals(project_goals::Operation),
    ProjectStatistics,
    MessageRendering(message_rendering::Operation),
    Logs(native_logs::Operation, Option<native_logs::Policies>),
    Projects,
    PublishCatalog,
    Sources,
    ObserveChatSend,
    ObserveNativeTurn,
    ObserveUsage,
    DiscoverNativeThread,
}

impl Operation {
    /// Looks up a request supported by the native cache.
    pub fn for_request(method: &str) -> Option<Self> {
        if method == "projects.list" {
            return Some(Self::Projects);
        }
        if method == "projects.statistics.read" {
            return Some(Self::ProjectStatistics);
        }
        if let Some(operation) = message_rendering::Operation::for_request(method) {
            return Some(Self::MessageRendering(operation));
        }
        project_tasks::Operation::for_request(method)
            .map(Self::Tasks)
            .or_else(|| project_goals::Operation::for_request(method).map(Self::ProjectGoals))
            .or_else(|| project_groups::Operation::for_request(method).map(Self::Groups))
            .or_else(|| project_entries::Operation::for_request(method).map(Self::ProjectEntries))
            .or_else(|| project_commands::Operation::for_request(method).map(Self::Commands))
            .or_else(|| project_rules::Operation::for_request(method).map(Self::Rules))
            .or_else(|| {
                project_command_groups::Operation::for_request(method).map(Self::CommandGroups)
            })
    }

    /// Returns the existing degraded response when the desktop cache is unavailable.
    pub fn without_cache(&self) -> Result<Value, CacheError> {
        match self {
            Self::Tasks(operation) => operation.without_cache(),
            Self::Commands(operation) => operation.without_cache(),
            Self::CommandGroups(operation) => operation.without_cache(),
            Self::Rules(_) => project_rules::Operation::without_cache(),
            Self::Groups(operation) => operation.without_cache(),
            Self::ProjectEntries(operation) => operation.without_cache(),
            Self::ProjectGoals(operation) => operation.without_cache(),
            Self::ProjectStatistics => Ok(project_statistics::empty()),
            Self::MessageRendering(_) => Err(CacheError::Invalid(
                "Message rendering persistence is unavailable",
            )),
            Self::Projects => Ok(json!([])),
            Self::PublishCatalog => Ok(json!(false)),
            Self::Sources => Ok(Value::Null),
            Self::ObserveChatSend
            | Self::ObserveNativeTurn
            | Self::DiscoverNativeThread
            | Self::ObserveUsage => Ok(Value::Null),
            Self::Logs(..) => Err(CacheError::Invalid("Application log store is unavailable")),
        }
    }

    /// Runs one cache operation on the ordered connection.
    fn execute(
        self,
        path: &Path,
        database: &mut Connection,
        params: &Value,
    ) -> Result<Value, CacheError> {
        match self {
            Self::Tasks(operation) => operation.execute(database, params),
            Self::Commands(operation) => operation.execute(database, params),
            Self::CommandGroups(operation) => operation.execute(database, params),
            Self::Rules(operation) => operation.execute(database, params),
            Self::Groups(operation) => operation.execute(database, params),
            Self::ProjectEntries(operation) => operation.execute(path, database, params),
            Self::ProjectGoals(operation) => operation.execute(database, params),
            Self::ProjectStatistics => project_statistics::read(database, params),
            Self::MessageRendering(operation) => operation.execute(database, params),
            Self::Logs(..) => unreachable!("logs require the ordered application log store"),
            Self::Projects => Ok(application_catalog::refresh_projects(database)),
            Self::Sources => Ok(application_catalog::source_records(database)?),
            Self::ObserveChatSend => {
                crate::native_chat_send::observe_item(database, params)?;
                Ok(Value::Null)
            }
            Self::ObserveNativeTurn => {
                crate::native_workspace::observe(database, &params["event"], &params["turn"])?;
                Ok(Value::Null)
            }
            Self::ObserveUsage => Ok(crate::native_usage::observe(database, params)?),
            Self::DiscoverNativeThread => {
                Ok(crate::native_thread_hierarchy::discover(database, params)?)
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
        logs: Option<native_logs::Store>,
        mut respond: impl FnMut(u64, Value, Result<Value, CacheError>) -> bool + Send + 'static,
    ) -> io::Result<(Self, JoinHandle<()>)> {
        let (requests, queued) = mpsc::sync_channel::<Request>(CAPACITY);
        let stopping = Arc::new(AtomicBool::new(false));
        let worker_stopping = Arc::clone(&stopping);
        let worker = thread::Builder::new()
            .name("application-cache".into())
            .spawn(move || {
                let mut connection = None;
                let mut logs = logs;
                if let Some(logs) = &mut logs
                    && let Err(error) = execute_logs(
                        &mut connection,
                        &database_path,
                        logs,
                        native_logs::Operation::Maintain,
                        None,
                        &Value::Null,
                    )
                {
                    eprintln!("Application log startup retention failed: {error}");
                }
                while let Ok(request) = queued.recv() {
                    if worker_stopping.load(Ordering::Acquire) {
                        break;
                    }
                    let result = match (request.operation, &mut logs) {
                        (Operation::Logs(operation, policies), Some(logs)) => execute_logs(
                            &mut connection,
                            &database_path,
                            logs,
                            operation,
                            policies,
                            &request.params,
                        ),
                        (operation @ Operation::Logs(..), None) => operation.without_cache(),
                        (operation, _) => {
                            execute(&mut connection, &database_path, operation, &request.params)
                        }
                    };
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
    operation.execute(database_path, database, params)
}

/// Keeps session logging available when the profile could not open a persistent cache.
fn execute_logs(
    connection: &mut Option<Connection>,
    database_path: &Path,
    logs: &mut native_logs::Store,
    operation: native_logs::Operation,
    policies: Option<native_logs::Policies>,
    params: &Value,
) -> Result<Value, CacheError> {
    let database = if logs.database_available {
        Some(match connection {
            Some(database) => database,
            None => connection.insert(open_cache(database_path)?),
        })
    } else {
        None
    };
    logs.execute(database, operation, policies, params)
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
