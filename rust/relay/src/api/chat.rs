use std::time::Duration;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use opencodex_remote_protocol::{CHAT_TIMEOUT_SECONDS, ChatOutcome, ChatRead};
use serde_json::Value;
use tokio::time::timeout;

use super::{Relay, Result, StoreError, unix_time};

/// Routes one read from an authenticated browser to an instance owned by its account.
pub(super) async fn read(
    State(relay): State<Relay>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(read): Json<ChatRead>,
) -> Result<Json<Value>> {
    relay.require_origin(&headers)?;
    let token = relay.session_token(&headers)?;
    let (generation, result) = {
        let mut registry = relay.registry()?;
        let now = unix_time();
        let (owner, _) = registry.store.session(token, now)?;
        registry.chat_requests.record(now, 600)?;
        registry.store.require_instance(owner, &id)?;
        registry.presence.read(&id, read)?
    };
    let outcome = timeout(Duration::from_secs(CHAT_TIMEOUT_SECONDS), result).await;
    let registry = relay.registry()?;
    let (owner, _) = registry.store.session(token, unix_time())?;
    registry.store.require_instance(owner, &id)?;
    if !registry.presence.is_current(&id, generation) {
        return Err(StoreError::Offline);
    }
    match outcome {
        Ok(Ok(ChatOutcome::Read(data))) => Ok(Json(data)),
        Ok(Ok(ChatOutcome::Missing)) => Err(StoreError::Missing),
        Ok(Ok(ChatOutcome::Busy)) => Err(StoreError::Busy),
        Ok(Ok(ChatOutcome::TooLarge)) => Err(StoreError::TooLarge),
        _ => Err(StoreError::Offline),
    }
}
