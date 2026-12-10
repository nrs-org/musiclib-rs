//! The player's recommendation profiles, kept here so every device shares
//! them: what auto-recommend and "Shuffle all" draw from. The player owns
//! the document's shape (profiles of a type — shuffle mix, a radio, a blend
//! of other profiles — with their settings; see the frontend's `Recommend`);
//! this module stores it whole, next to the DB in
//! `recommend_profiles.json`.
//!
//! - `GET /api/recommend/profiles`: the document, with `revision` (0 and
//!   no `profiles` before anything was saved).
//! - `PUT /api/recommend/profiles`: replaces it. The body's `revision` must
//!   be the stored one, so a device editing an older copy doesn't overwrite
//!   another's change: otherwise `409` with the stored document. Answers
//!   the saved document, `revision` one higher.

use std::path::PathBuf;

use bytes::Bytes;
use hyper::{Method, StatusCode};
use serde_json::{Value, json};
use tracing::warn;

use crate::{
    respond::{self, HyperResponse},
    state::AppState,
};

const PATH: &str = "/api/recommend/profiles";
/// Far more than any hand-made set of profiles.
const MAX_BYTES: usize = 512 * 1024;

pub struct Store {
    path: PathBuf,
    /// Held across read-check-write, so two saves can't both pass the
    /// revision check.
    lock: tokio::sync::Mutex<()>,
}

impl Store {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            lock: tokio::sync::Mutex::new(()),
        }
    }

    async fn read(&self) -> anyhow::Result<Value> {
        match tokio::fs::read(&self.path).await {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(json!({ "revision": 0 })),
            Err(e) => Err(e.into()),
        }
    }

    async fn write(&self, doc: &Value) -> anyhow::Result<()> {
        let tmp = self.path.with_extension("json.tmp");
        tokio::fs::write(&tmp, serde_json::to_vec_pretty(doc)?).await?;
        tokio::fs::rename(tmp, &self.path).await?;
        Ok(())
    }
}

fn revision(doc: &Value) -> u64 {
    doc.get("revision").and_then(Value::as_u64).unwrap_or(0)
}

pub fn handles(path: &str) -> bool {
    path == PATH
}

pub async fn route(state: &AppState, method: &Method, body: Bytes) -> HyperResponse {
    let store = &state.recommend_profiles;
    let _held = store.lock.lock().await;
    let stored = match store.read().await {
        Ok(doc) => doc,
        Err(e) => {
            warn!("reading {}: {e:#}", store.path.display());
            return respond::error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "read_failed",
                &e.to_string(),
            );
        }
    };
    match *method {
        Method::GET => respond::json(StatusCode::OK, stored),
        Method::PUT => {
            if body.len() > MAX_BYTES {
                return respond::error(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "too_large",
                    "profiles document too large",
                );
            }
            let mut doc: Value = match serde_json::from_slice(&body) {
                Ok(v) => v,
                Err(e) => {
                    return respond::error(
                        StatusCode::BAD_REQUEST,
                        "invalid_input",
                        &e.to_string(),
                    );
                }
            };
            if let Err(why) = check(&doc) {
                return respond::error(StatusCode::BAD_REQUEST, "invalid_input", why);
            }
            if revision(&doc) != revision(&stored) {
                return respond::json(
                    StatusCode::CONFLICT,
                    json!({ "code": "conflict", "current": stored }),
                );
            }
            doc["revision"] = json!(revision(&stored) + 1);
            if let Err(e) = store.write(&doc).await {
                warn!("writing {}: {e:#}", store.path.display());
                return respond::error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "write_failed",
                    &e.to_string(),
                );
            }
            respond::json(StatusCode::OK, doc)
        }
        _ => respond::method_not_allowed(),
    }
}

/// The little the server relies on: an object with a `profiles` array of
/// objects, each with a string `id`, none twice.
fn check(doc: &Value) -> Result<(), &'static str> {
    let profiles = doc
        .get("profiles")
        .and_then(Value::as_array)
        .ok_or("profiles must be an array")?;
    let mut ids = std::collections::HashSet::new();
    for p in profiles {
        let id = p
            .get("id")
            .and_then(Value::as_str)
            .ok_or("every profile needs a string id")?;
        if !ids.insert(id) {
            return Err("profile ids must be unique");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_wants_unique_string_ids() {
        assert!(check(&json!({ "profiles": [{ "id": "a" }, { "id": "b" }] })).is_ok());
        assert!(check(&json!({ "profiles": [{ "id": "a" }, { "id": "a" }] })).is_err());
        assert!(check(&json!({ "profiles": [{ "id": 1 }] })).is_err());
        assert!(check(&json!({ "auto": "a" })).is_err());
    }
}
