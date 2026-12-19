mod audio;
mod engine;
mod transcript;

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc::SyncSender};

use serde_json::Value;

use crate::application_catalog::Source;
use crate::application_wire::{Endpoint, Incoming, invalid, response};
use crate::native_runtime::Context;
use crate::native_worktree_activity::source_update_guard;
use crate::profile_settings::DICTATION_LANGUAGES;

pub(crate) use audio::decode as decode_audio;

/// Owns the current recording for one desktop connection.
#[derive(Default)]
pub(crate) struct Dictation {
    active: Arc<Mutex<Option<Active>>>,
}

struct Session {
    id: String,
    cancelled: AtomicBool,
}

struct Active {
    session: Arc<Session>,
    pending_cancellations: Vec<(u64, SyncSender<Incoming>)>,
}

/// Holds exclusive recording ownership until its isolated process has been reaped.
pub(crate) struct Recording {
    active: Arc<Mutex<Option<Active>>>,
    session: Arc<Session>,
}

impl Dictation {
    /// Validates the renderer contract and reserves the slot before spawning the job.
    pub fn reserve(&self, input: &Value, settings: &Value) -> io::Result<Recording> {
        let id = validate(input)?;
        if settings["dictation"]["enabled"] != true
            || settings["dictation"]["backend"] != input["backend"]
        {
            return Err(invalid("Dictation is disabled or its backend changed."));
        }
        let codex = input["backend"] == "codex";
        if codex && input["sourceId"].is_null() {
            return Err(invalid("Codex dictation requires an available source."));
        }
        let mut active = self.active.lock().unwrap();
        if active.is_some() {
            let message = if codex {
                "Codex dictation is busy."
            } else {
                "Dictation is busy."
            };
            return Err(io::Error::other(message));
        }
        let session = Arc::new(Session {
            id: id.into(),
            cancelled: AtomicBool::new(false),
        });
        *active = Some(Active {
            session: session.clone(),
            pending_cancellations: Vec::new(),
        });
        Ok(Recording {
            active: self.active.clone(),
            session,
        })
    }

    /// Marks the matching job and defers any caller's reply until the process has stopped.
    pub fn cancel(&self, id: Option<&str>, reply: Option<(u64, SyncSender<Incoming>)>) -> bool {
        let mut active = self.active.lock().unwrap();
        let Some(active) = active
            .as_mut()
            .filter(|active| id.is_none_or(|id| id == active.session.id))
        else {
            return false;
        };
        if let Some(reply) = reply {
            active.pending_cancellations.push(reply);
        }
        active.session.cancelled.store(true, Ordering::Release);
        true
    }
}

impl Recording {
    /// Indicates whether the renderer cancelled this exact recording.
    pub fn is_cancelled(&self) -> bool {
        self.session.cancelled.load(Ordering::Acquire)
    }

    /// Runs on the source's configured launcher without sharing its chat session.
    pub fn transcribe(self, context: &Context, mut input: Value) -> io::Result<String> {
        let cancelled = || self.session.cancelled.load(Ordering::Acquire) || context.is_stopping();
        check(cancelled)?;
        let encoded = input["audioBase64"].take();
        let pcm = audio::decode(encoded.as_str().unwrap_or_default())?;
        drop(encoded);
        let source = Source::select(
            &context.cache,
            input["sourceId"].as_str(),
            &context.settings,
        )?;
        let _guard = source_update_guard(&context.cache, &source.id, false)?;
        let audio = audio::prepare(&pcm);
        drop(pcm);
        check(cancelled)?;
        engine::transcribe(context, &source, &audio, cancelled)
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        let active = self.active.lock().unwrap().take();
        if let Some(active) = active {
            for (id, output) in active.pending_cancellations {
                let _ = output.send(Incoming {
                    endpoint: Endpoint::NativeOutput,
                    message: Ok(Some(response(id, Ok(None)))),
                });
            }
        }
    }
}

/// Checks the bounded transport envelope without reading or reporting its payload.
fn validate(input: &Value) -> io::Result<&str> {
    let id = input["sessionId"].as_str().filter(|value| {
        (1..=100).contains(&value.len())
            && !matches!(*value, "install" | "remove")
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    });
    let valid_audio = input["audioBase64"].as_str().is_some_and(|value| {
        (4..=audio::MAX_ENCODED_BYTES).contains(&value.len()) && value.len().is_multiple_of(4)
    });
    let valid_language = input["language"]
        .as_str()
        .is_some_and(|language| DICTATION_LANGUAGES.contains(&language));
    if let Some(id) = id
        && (input["sourceId"].is_string() || input["sourceId"].is_null())
        && matches!(input["backend"].as_str(), Some("codex" | "local"))
        && valid_language
        && valid_audio
    {
        return Ok(id);
    }
    Err(invalid("Invalid dictation recording."))
}

/// Returns the same cancellation outcome while decoding, waiting for RPCs or finalizing.
fn check(cancelled: impl Fn() -> bool) -> io::Result<()> {
    if cancelled() {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "Dictation cancelled.",
        ));
    }
    Ok(())
}
