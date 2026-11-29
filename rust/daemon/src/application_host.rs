use std::collections::BTreeMap;

use serde_json::{Value, json};

// TypeScript peers allocate ascending IDs. Rust reserves the upper half of the safe integer space.
const FIRST_DAEMON_HOST_ID: u64 = 1 << 52;
const LAST_SAFE_ID: u64 = (1 << 53) - 1;

struct PendingDialog {
    request_id: u64,
    images_only: bool,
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
        if self.next_id > LAST_SAFE_ID {
            return Err("The application has exhausted its native request IDs.");
        }
        let id = self.next_id;
        self.next_id += 1;
        self.pending.insert(
            id,
            PendingDialog {
                request_id,
                images_only: request == "attachments.pickImages",
            },
        );
        Ok(Some(
            json!({ "kind": "request", "id": id, "method": "host.request", "params": { "type": dialog } }),
        ))
    }

    /// Recognizes responses to the application's native dialogs.
    pub fn owns(id: u64) -> bool {
        id >= FIRST_DAEMON_HOST_ID
    }

    /// Converts a desktop dialog response back to its originating application request.
    pub fn complete(&mut self, id: u64, mut response: Value) -> Option<Value> {
        let dialog = self.pending.remove(&id)?;
        response["id"] = json!(dialog.request_id);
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
