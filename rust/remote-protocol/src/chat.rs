use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const CHAT_VERSION_HEADER: &str = "x-opencodex-chat-version";
pub const CHAT_VERSION: &str = "1";
pub const COMMAND_DETAILS_HEADER: &str = "x-opencodex-command-details";
pub const COMMAND_DETAILS_VERSION: &str = "1";
pub const MAX_CHAT_FRAME: usize = 2 * 1024 * 1024;
pub const CHAT_TIMEOUT_SECONDS: u64 = 8;

/// Read-only operations with explicit project and conversation targets.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(
    tag = "op",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum ChatRead {
    Projects,
    Threads {
        project_id: String,
        offset: Option<u32>,
    },
    Open {
        project_id: String,
        thread_id: String,
    },
    Older {
        project_id: String,
        thread_id: String,
        cursor: String,
    },
    Follow {
        project_id: String,
        thread_id: String,
        after: Position,
    },
    CommandDetails {
        project_id: String,
        thread_id: String,
        turn_id: String,
        item_id: String,
    },
}

/// Points at a revision already included in the browser's conversation.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Position {
    pub stream_id: String,
    pub revision: u64,
}

/// Correlates a read with the socket that carries its reply.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ChatRequest {
    pub id: u64,
    pub read: ChatRead,
}

/// Returns only the projection for a pending read or a public failure code.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ChatReply {
    pub id: u64,
    pub outcome: ChatOutcome,
}

/// Compact status codes keep local execution errors out of the web response.
#[derive(Deserialize, Serialize)]
#[serde(tag = "status", content = "data", rename_all = "camelCase")]
pub enum ChatOutcome {
    Read(Value),
    Missing,
    Unavailable,
    Busy,
    TooLarge,
}
