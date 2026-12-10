//! The YouTube account the radios sign in with, managed from the player's
//! settings: forwards to the ytmusicapi helper's `/account` endpoints (see
//! `src/bin/ytmusicapi_server.py`), which keep the cookies. No cookie ever
//! passes through here on its way out: the answers carry only the account's
//! name, handle and photo.
//!
//! - `GET /api/youtube/account`: `{"signed_in", "name", "handle", "photo",
//!   "source", "label", "ytmusic_auth_file"}`.
//! - `GET /api/youtube/account/browsers`: browser profiles to copy the
//!   YouTube login from, `[{"id", "label", "youtube_login"}]`.
//! - `POST /api/youtube/account/import` `{"browser": id}`: copies that
//!   profile's youtube.com cookies.
//! - `POST /api/youtube/account/paste` `{"text"}`: saves pasted cookies.
//! - `DELETE /api/youtube/account`: signs out.
//!
//! Signing in or out drops the radios' cached answers, so the next batch
//! reflects the change.

use std::time::Duration;

use bytes::Bytes;
use hyper::{Method, StatusCode};
use serde_json::Value;

use crate::{
    respond::{self, HyperResponse},
    youtube_radio,
};

const PREFIX: &str = "/api/youtube/account";
/// Copying from a browser runs yt-dlp, which may wait on a keyring.
const IMPORT_TIMEOUT: Duration = Duration::from_secs(90);

pub fn handles(path: &str) -> bool {
    path == PREFIX || path.starts_with("/api/youtube/account/")
}

pub async fn route(method: &Method, path: &str, body: Bytes) -> HyperResponse {
    let sub = &path[PREFIX.len()..];
    let allowed = matches!(
        (method, sub),
        (&Method::GET, "" | "/browsers")
            | (&Method::POST, "/import" | "/paste")
            | (&Method::DELETE, "")
    );
    if !allowed {
        return if matches!(sub, "" | "/browsers" | "/import" | "/paste") {
            respond::method_not_allowed()
        } else {
            respond::not_found()
        };
    }
    let base = match youtube_radio::helper_url() {
        Ok(base) => base,
        Err(e) => {
            return respond::error(StatusCode::SERVICE_UNAVAILABLE, "no_helper", &e.to_string());
        }
    };
    let url = format!("{base}/account{sub}");
    let mut req = youtube_radio::http()
        .request(method.clone(), &url)
        .timeout(IMPORT_TIMEOUT);
    if *method == Method::POST {
        req = req
            .header("Content-Type", "application/json")
            .body(body.to_vec());
    }
    let resp = match req.send().await {
        Ok(resp) => resp,
        Err(e) => {
            return respond::error(
                StatusCode::BAD_GATEWAY,
                "helper_unreachable",
                &format!("ytmusicapi helper: {e}"),
            );
        }
    };
    let status = StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let value: Value = match resp.json().await {
        Ok(v) => v,
        Err(e) => {
            return respond::error(
                StatusCode::BAD_GATEWAY,
                "helper_bad_answer",
                &format!("ytmusicapi helper: {e}"),
            );
        }
    };
    if !status.is_success() {
        let message = value
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("failed");
        return respond::error(status, "youtube_account", message);
    }
    if *method != Method::GET {
        youtube_radio::clear_cache();
    }
    respond::json(StatusCode::OK, value)
}
