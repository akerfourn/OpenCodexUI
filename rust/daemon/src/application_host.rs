use std::collections::BTreeMap;

use serde_json::{Value, json};

// TypeScript peers allocate ascending IDs. Rust reserves the upper half of the safe integer space.
const FIRST_DAEMON_HOST_ID: u64 = 1 << 52;
const LAST_SAFE_ID: u64 = (1 << 53) - 1;

struct PendingDialog {
    request_id: u64,
    images_only: bool,
    project: Option<Value>,
}

/// Correlates native dialogs initiated by the daemon independently of the worker's callbacks.
pub(crate) struct HostDialogs {
    next_id: u64,
    pending: BTreeMap<u64, PendingDialog>,
}

impl HostDialogs {
    /// Reserves a private range of callback IDs for the daemon.
    pub fn new() -> Self {
        Self {
            next_id: FIRST_DAEMON_HOST_ID,
            pending: BTreeMap::new(),
        }
    }

    /// Starts source-independent file requests using the desktop's native chooser.
    pub fn open(&mut self, request_id: u64, request: &str) -> Result<Option<Value>, &'static str> {
        let dialog = match request {
            "attachments.pickFiles" | "attachments.pickImages" => "pickAttachmentFiles",
            "sources.pickExecutable" => "pickExecutableFile",
            _ => return Ok(None),
        };
        self.issue(
            request_id,
            request == "attachments.pickImages",
            None,
            json!({"type": dialog}),
        )
        .map(Some)
    }

    /// Captures the source and mode when the native project chooser is opened.
    pub fn open_project(&mut self, request_id: u64, params: &Value) -> Result<Value, &'static str> {
        let mode = match params["mode"].as_str() {
            Some(mode @ ("open" | "create")) => mode,
            _ => return Err("Invalid project selection mode."),
        };
        let project = json!({"type":"projects.open","sourceId":params["sourceId"],"createIfMissing":mode=="create"});
        self.issue(
            request_id,
            false,
            Some(project),
            json!({"type":"pickProjectDirectory","mode":mode}),
        )
    }

    /// Allocates a request correlation for an Electron-owned dialog.
    fn issue(
        &mut self,
        request_id: u64,
        images_only: bool,
        project: Option<Value>,
        params: Value,
    ) -> Result<Value, &'static str> {
        if self.next_id > LAST_SAFE_ID {
            return Err("The application has exhausted its native request IDs.");
        }
        let id = self.next_id;
        self.next_id += 1;
        self.pending.insert(
            id,
            PendingDialog {
                request_id,
                images_only,
                project,
            },
        );
        Ok(json!({ "kind": "request", "id": id, "method": "host.request", "params": params }))
    }

    /// Recognizes responses to the application's native dialogs.
    pub fn owns(id: u64) -> bool {
        id >= FIRST_DAEMON_HOST_ID
    }

    /// Converts a desktop dialog response back to its originating application request.
    pub fn complete(&mut self, id: u64, mut response: Value) -> Option<Value> {
        let dialog = self.pending.remove(&id)?;
        response["id"] = json!(dialog.request_id);
        if response["ok"] == true
            && let Some(mut project) = dialog.project
            && let Some(path) = response["result"].as_str()
        {
            project["projectPath"] = json!(path);
            response["selectedProject"] = project;
        }
        if response["ok"] == true && dialog.images_only {
            let images = response["result"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|attachment| attachment["kind"] == "image")
                .cloned()
                .collect::<Vec<_>>();
            response["result"] = Value::Array(images);
        }
        Some(response)
    }
}
