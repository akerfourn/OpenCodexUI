mod api;
mod pairing;
mod presence;
mod store;

use std::path::Path;

use axum::Router;
use opencodex_remote_protocol::relay_origin;

pub use store::StoreError;

/// Provisions a self-hosted account and returns its one-time displayed login key.
pub fn create_account(path: &Path, name: &str) -> Result<String, StoreError> {
    store::Store::open(path)?.create_account(name)
}

/// Serves the pairing page and the versioned daemon and browser endpoints.
pub fn router(path: &Path, origin: &str) -> Result<Router, StoreError> {
    let origin = relay_origin(origin)?;
    Ok(api::router(store::Store::open(path)?, origin))
}
