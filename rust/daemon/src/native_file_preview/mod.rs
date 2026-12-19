mod http;
mod listener;

use std::collections::{HashMap, VecDeque};
use std::io;
use std::sync::{Arc, Mutex, Weak};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::application_wire::invalid;
use crate::native_runtime::{Context, required};
use crate::native_workspace_files;
use http::{Asset, Status};
use listener::Listener;

const MAX_SESSIONS: usize = 16;
const MAX_HTML_BYTES: usize = 2 * 1024 * 1024;
const MAX_ASSET_BYTES: usize = 10 * 1024 * 1024;
const MAX_CACHED_BYTES: usize = 32 * 1024 * 1024;
const MAX_CACHED_ASSETS: usize = 64;

/// Owns the loopback server and capabilities for one application connection.
#[derive(Default)]
pub(crate) struct FilePreviews {
    registry: Arc<Mutex<Registry>>,
    listener: Mutex<Option<Listener>>,
}

/// Binds a request to the renderer that submitted it without keeping the listener alive.
#[derive(Clone)]
pub(crate) struct PreviewRequests {
    owner: Weak<FilePreviews>,
    generation: u64,
}

#[derive(Default)]
struct Registry {
    generation: u64,
    closed: bool,
    sessions: HashMap<String, Arc<Session>>,
}

struct Session {
    context: Context,
    target: Value,
    document: Arc<Asset>,
    assets: Mutex<Assets>,
}

#[derive(Default)]
struct Assets {
    entries: VecDeque<(String, Arc<Asset>)>,
    bytes: usize,
}

impl FilePreviews {
    /// Captures the current renderer before an asynchronous request can outlive it.
    pub(crate) fn requests(self: &Arc<Self>) -> PreviewRequests {
        PreviewRequests {
            owner: Arc::downgrade(self),
            generation: self.registry.lock().unwrap().generation,
        }
    }

    /// Invalidates all visible and in-flight viewer capabilities on renderer loss.
    pub(crate) fn clear(&self) {
        let mut registry = self.registry.lock().unwrap();
        registry.generation = registry.generation.wrapping_add(1);
        registry.sessions.clear();
    }

    /// Rejects late opens and releases the loopback sockets once source calls can settle.
    pub(crate) fn shutdown(&self) {
        let listener = {
            let mut listener = self.listener.lock().unwrap();
            let mut registry = self.registry.lock().unwrap();
            registry.closed = true;
            registry.sessions.clear();
            listener.take()
        };
        drop(listener);
    }

    /// Checks the original file and captures unsaved HTML before issuing a scoped URL.
    fn open(&self, context: &Context, request: &Value) -> io::Result<Value> {
        self.registry.lock().unwrap().check(context)?;
        let content = request["content"]
            .as_str()
            .filter(|text| text.len() <= MAX_HTML_BYTES)
            .ok_or_else(|| invalid("HTML preview exceeds 2 MiB."))?;
        let target = &request["target"];
        let path = required(target, "path")?;
        let encoded_path =
            http::encode_path(path).ok_or_else(|| invalid("Invalid HTML preview path."))?;
        let checked = file(context, target, "workspaceFiles.stat")?;
        if checked["ok"] != true {
            return Err(io::Error::other(
                checked["details"].as_str().unwrap_or("File access denied."),
            ));
        }
        if checked["value"]["kind"] != "file" {
            return Err(invalid("HTML previews require a regular file."));
        }

        let mut listener = self.listener.lock().unwrap();
        let mut registry = self.registry.lock().unwrap();
        registry.check(context)?;
        if listener.is_none() {
            *listener = Some(Listener::start(self.registry.clone())?);
        }
        let id = capability(&registry);
        let origin = listener.as_ref().unwrap().origin();
        registry.sessions.insert(
            id.clone(),
            Arc::new(Session {
                context: context.clone(),
                target: target.clone(),
                document: Arc::new(Asset {
                    data: content.as_bytes().into(),
                    mime_type: "text/html; charset=utf-8".into(),
                }),
                assets: Mutex::default(),
            }),
        );
        Ok(json!({"id":id,"url":format!("{origin}/{id}/{encoded_path}")}))
    }
}

impl Registry {
    /// Bounds retained content and prevents a stale open from publishing a capability.
    fn check(&self, context: &Context) -> io::Result<()> {
        if self.closed || self.generation != context.previews.generation {
            return Err(io::Error::other("HTML preview is unavailable."));
        }
        if self.sessions.len() >= MAX_SESSIONS {
            return Err(io::Error::other("Too many HTML previews are open."));
        }
        Ok(())
    }
}

impl PreviewRequests {
    /// Handles the existing desktop HTML preview requests in standalone mode.
    pub(crate) fn execute(&self, context: &Context, request: &Value) -> io::Result<Value> {
        let owner = self
            .owner
            .upgrade()
            .ok_or_else(|| io::Error::other("HTML preview is unavailable."))?;
        if request["type"] == "filePreview.open" {
            return owner.open(context, request);
        }
        let mut registry = owner.registry.lock().unwrap();
        registry.sessions.remove(required(request, "id")?);
        Ok(json!({"ok":true}))
    }
}

/// Serves only live capabilities and rechecks access even for cached media.
fn resolve(registry: &Mutex<Registry>, id: &str, path: &str) -> Result<Arc<Asset>, Status> {
    let session = registry
        .lock()
        .unwrap()
        .sessions
        .get(id)
        .cloned()
        .ok_or(Status::NotFound)?;
    let asset = session.read(path)?;
    let registry = registry.lock().unwrap();
    if registry
        .sessions
        .get(id)
        .is_none_or(|current| !Arc::ptr_eq(current, &session))
    {
        return Err(Status::NotFound);
    }
    Ok(asset)
}

impl Session {
    /// Uses the captured workspace for all paths and reapplies saved link grants.
    fn read(&self, path: &str) -> Result<Arc<Asset>, Status> {
        let mut target = self.target.clone();
        target["path"] = json!(path);
        let access = file(&self.context, &target, "workspaceFiles.stat")?;
        if access["ok"] != true {
            return Err(Status::Forbidden);
        }
        if access["value"]["kind"] != "file" {
            return Err(Status::NotFound);
        }
        if self.target["path"] == path {
            return Ok(self.document.clone());
        }
        if let Some(asset) = self.assets.lock().unwrap().get(path) {
            return Ok(asset);
        }
        let snapshot = file(&self.context, &target, "workspaceFiles.previewAsset")?;
        if snapshot["ok"] != true {
            return Err(if snapshot["code"] == "tooLarge" {
                Status::TooLarge
            } else {
                Status::Forbidden
            });
        }
        let asset = Arc::new(decode_asset(&snapshot["value"]).ok_or(Status::TooLarge)?);
        Ok(self.assets.lock().unwrap().insert(path, asset))
    }
}

impl Assets {
    /// Shares immutable bytes across simultaneous media ranges for the same file.
    fn get(&self, path: &str) -> Option<Arc<Asset>> {
        self.entries
            .iter()
            .find(|(name, _)| name == path)
            .map(|(_, asset)| asset.clone())
    }

    /// Keeps the first snapshot and evicts old files within both cache limits.
    fn insert(&mut self, path: &str, asset: Arc<Asset>) -> Arc<Asset> {
        if let Some(cached) = self.get(path) {
            return cached;
        }
        let size = asset.data.len();
        while self.entries.len() >= MAX_CACHED_ASSETS || self.bytes + size > MAX_CACHED_BYTES {
            let (_, removed) = self.entries.pop_front().unwrap();
            self.bytes -= removed.data.len();
        }
        self.bytes += size;
        self.entries.push_back((path.into(), asset.clone()));
        asset
    }
}

/// Uses the same contract and ownership checks as the editor's file requests.
fn file(context: &Context, target: &Value, method: &str) -> io::Result<Value> {
    native_workspace_files::execute(context, &json!({"type":method,"target":target}), method)
}

/// Validates source output before writing a MIME header or serving decoded bytes.
fn decode_asset(snapshot: &Value) -> Option<Asset> {
    let encoded = snapshot["dataBase64"].as_str()?;
    let size = usize::try_from(snapshot["byteLength"].as_u64()?).ok()?;
    let mime_type = snapshot["mimeType"].as_str()?;
    if size > MAX_ASSET_BYTES || encoded.len() != size.div_ceil(3) * 4 {
        return None;
    }
    if !http::valid_mime_type(mime_type) {
        return None;
    }
    let data = STANDARD.decode(encoded).ok()?;
    (data.len() == size).then(|| Asset {
        data: data.into(),
        mime_type: mime_type.into(),
    })
}

/// Returns an unpredictable URL segment without relying on filename secrecy.
fn capability(registry: &Registry) -> String {
    loop {
        let id = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        if !registry.sessions.contains_key(&id) {
            return id;
        }
    }
}
