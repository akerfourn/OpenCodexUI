mod features;
mod inference;
mod model;
mod transcript;
mod worker;

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc::SyncSender};

use serde_json::{Value, json};

use crate::application_wire::{Endpoint, Incoming, invalid, response};
use crate::native_runtime::Context;

pub(crate) use worker::serve as serve_worker;

/// Owns model installation and local CPU inference for one application connection.
#[derive(Clone, Default)]
pub(crate) struct LocalDictation(Arc<Mutex<State>>);

#[derive(Default)]
struct State {
    operation: Option<Active>,
    error: Option<String>,
}

struct Active {
    installing: Option<String>,
    progress: Option<u8>,
    cancelled: Arc<AtomicBool>,
    waiting: Vec<(u64, SyncSender<Incoming>)>,
}

/// Reserves an operation until its worker and storage lock are released.
pub(crate) struct Job {
    owner: LocalDictation,
    model: Option<String>,
    cancelled: Arc<AtomicBool>,
}

impl LocalDictation {
    /// Reads legacy-compatible installation information together with live job progress.
    pub fn state(&self, context: &Context) -> io::Result<Value> {
        let storage = model::Storage::from_open(&context.options)?;
        let (installing, progress, mut error) = {
            let state = self.0.lock().unwrap();
            let installing = state
                .operation
                .as_ref()
                .and_then(|job| job.installing.clone());
            let progress = state.operation.as_ref().and_then(|job| job.progress);
            (installing, progress, state.error.clone())
        };
        let installed = if installing.is_some() {
            None
        } else {
            match storage.installed() {
                Ok(model) => model,
                Err(failure) => {
                    error.get_or_insert_with(|| failure.to_string());
                    None
                }
            }
        };
        Ok(
            json!({"installedModelId": installed, "downloadingModelId": installing,
            "progress": progress, "error": error}),
        )
    }

    /// Reserves the model operation before the next renderer frame can cancel it.
    pub fn begin(&self, model: Option<&str>) -> io::Result<Job> {
        if let Some(model) = model {
            self::model::get(model)?;
        }
        let mut state = self.0.lock().unwrap();
        if state.operation.is_some() {
            return Err(io::Error::other("Dictation is busy."));
        }
        let cancelled = Arc::new(AtomicBool::new(false));
        if model.is_some() {
            state.error = None;
        }
        state.operation = Some(Active {
            installing: model.map(str::to_owned),
            progress: model.map(|_| 0),
            cancelled: cancelled.clone(),
            waiting: Vec::new(),
        });
        Ok(Job {
            owner: self.clone(),
            model: model.map(str::to_owned),
            cancelled,
        })
    }

    /// Cancels an installation and defers the response until its files are released.
    pub fn cancel_install(&self, reply: Option<(u64, SyncSender<Incoming>)>) -> bool {
        let mut state = self.0.lock().unwrap();
        let Some(job) = state
            .operation
            .as_mut()
            .filter(|job| job.installing.is_some())
        else {
            return false;
        };
        job.cancelled.store(true, Ordering::Release);
        if let Some(reply) = reply {
            job.waiting.push(reply);
        }
        true
    }

    /// Sends model metadata to the current renderer without including audio or transcripts.
    fn publish(&self, context: &Context) -> io::Result<Value> {
        let state = self.state(context)?;
        context.emit(json!({"type":"dictation.models.state", "state":state}))?;
        Ok(state)
    }
}

impl Job {
    /// Downloads and validates a model under the owning profile's exclusive storage lock.
    pub fn install(self, context: &Context) -> io::Result<Value> {
        self.owner.publish(context)?;
        let owner = self.owner.clone();
        let result = self.install_model(context, self.model.as_deref().expect("reserved model"));
        if let Err(error) = &result
            && error.kind() != io::ErrorKind::Interrupted
        {
            owner.0.lock().unwrap().error = Some(error.to_string());
        }
        drop(self);
        owner.publish(context)
    }

    /// Deletes the model files and marker while leaving other profile data intact.
    pub fn remove(self, context: &Context) -> io::Result<Value> {
        let storage = model::Storage::from_open(&context.options)?;
        let lock = storage.lock()?;
        storage.remove()?;
        drop(lock);
        let owner = self.owner.clone();
        owner.0.lock().unwrap().error = None;
        drop(self);
        owner.publish(context)
    }

    /// Runs offline on the selected installed model and reaps its child before releasing the slot.
    pub fn transcribe(
        self,
        context: &Context,
        audio: String,
        language: String,
        cancelled: impl Fn() -> bool,
    ) -> io::Result<String> {
        let storage = model::Storage::from_open(&context.options)?;
        let _lock = storage.lock()?;
        if storage.installed()?.as_deref() != context.settings["dictation"]["modelId"].as_str() {
            return Err(invalid("Download the selected dictation model first."));
        }
        worker::run(
            worker::Request {
                directory: storage.directory(),
                library: library(&context.options)?,
                operation: worker::Operation::Transcribe { audio, language },
            },
            cancelled,
            |_| {},
        )
    }

    /// Removes incomplete downloads on failure and publishes a marker only after worker teardown.
    fn install_model(&self, context: &Context, model: &str) -> io::Result<()> {
        let is_cancelled = || self.cancelled.load(Ordering::Acquire) || context.is_stopping();
        if is_cancelled() {
            return Err(cancelled());
        }
        let library = library(&context.options)?;
        let storage = self::model::Storage::from_open(&context.options)?;
        let _lock = storage.lock()?;
        storage.remove()?;
        std::fs::create_dir(storage.directory())?;
        let result = worker::run(
            worker::Request {
                directory: storage.directory(),
                library,
                operation: worker::Operation::Install {
                    model: model.to_owned(),
                },
            },
            is_cancelled,
            |percent| {
                let mut state = self.owner.0.lock().unwrap();
                if let Some(job) = state.operation.as_mut() {
                    job.progress = Some(percent.min(95));
                }
                drop(state);
                let _ = self.owner.publish(context);
            },
        )
        .and_then(|_| {
            if is_cancelled() {
                return Err(cancelled());
            }
            storage.publish(model)?;
            if is_cancelled() {
                return Err(cancelled());
            }
            Ok(())
        });
        if result.is_err() {
            storage.remove()?;
        }
        result
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        let saved = self.owner.0.lock().unwrap().operation.take();
        if let Some(job) = saved {
            for (id, output) in job.waiting {
                let _ = output.send(Incoming {
                    endpoint: Endpoint::NativeOutput,
                    message: Ok(Some(response(id, Ok(None)))),
                });
            }
        }
    }
}

/// Uses the explicit, trusted library path or a runtime shipped next to a standalone daemon.
fn library(options: &Value) -> io::Result<PathBuf> {
    let path = if let Some(path) = options["dictationRuntimePath"].as_str() {
        PathBuf::from(path)
    } else {
        let file = if cfg!(windows) {
            "onnxruntime.dll"
        } else if cfg!(target_os = "macos") {
            "libonnxruntime.1.21.0.dylib"
        } else {
            "libonnxruntime.so.1.21.0"
        };
        std::env::current_exe()?.with_file_name(file)
    };
    if path.is_absolute() && Path::is_file(&path) {
        return Ok(path);
    }
    Err(invalid(
        "The local dictation ONNX Runtime library is unavailable.",
    ))
}

/// Provides a cancellation outcome understood by callers of either dictation engine.
fn cancelled() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "Dictation cancelled.")
}
