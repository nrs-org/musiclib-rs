//! The player's plays, added to the YouTube account's youtube.com and
//! YouTube Music histories, which each recommend from their own. The
//! embedded player plays signed out (its youtube.com cookies are
//! third-party), so it records nothing there; instead each play of a track
//! with a YouTube video source is reported to the ytmusicapi helper
//! (`/history/*`, see `src/bin/ytmusicapi_server.py`), which sends each
//! the pings its own web player sends, signed in with the helper's
//! account. That holds for every play of such a track, whichever source
//! the device played.
//!
//! `plays` calls `play_started` and `play_progressed` after each report it
//! stores; both work in the background, and a failure is only logged.
//!
//! - `GET /api/youtube/history`: `{"enabled"}`.
//! - `PUT /api/youtube/history` `{"enabled"}`: turns reporting on or off
//!   (on unless turned off).

use std::sync::Arc;

use anyhow::{Context as _, bail};
use hyper::{Method, StatusCode};
use musiclib_rs::providers::backends::youtube_api::{self, canonicalize::match_video_url};
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::{debug, info, warn};

use crate::{
    radio,
    respond::{self, HyperResponse},
    state::AppState,
    youtube_radio,
};

const PATH: &str = "/api/youtube/history";
/// The `setting` that turns reporting off when "0".
const SETTING: &str = "youtube_history";

pub fn handles(path: &str) -> bool {
    path == PATH
}

pub async fn route(state: &Arc<AppState>, method: &Method, body: &[u8]) -> HyperResponse {
    #[derive(Deserialize)]
    struct Body {
        enabled: bool,
    }
    match *method {
        Method::GET => respond::json(StatusCode::OK, json!({ "enabled": enabled(state).await })),
        Method::PUT => {
            let Ok(Body { enabled }) = serde_json::from_slice(body) else {
                return respond::error(
                    StatusCode::BAD_REQUEST,
                    "invalid_input",
                    "expected {\"enabled\": <bool>}",
                );
            };
            match state
                .db
                .set_setting(SETTING, if enabled { "1" } else { "0" })
                .await
            {
                Ok(()) => respond::json(StatusCode::OK, json!({ "enabled": enabled })),
                Err(e) => respond::error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal",
                    &e.to_string(),
                ),
            }
        }
        _ => respond::method_not_allowed(),
    }
}

async fn enabled(state: &AppState) -> bool {
    match state.db.setting(SETTING).await {
        Ok(value) => value.as_deref() != Some("0"),
        Err(e) => {
            warn!("reading the {SETTING} setting: {e}");
            false
        }
    }
}

/// Play `play_id` of `entry_id` started (or resumed on another device).
pub fn play_started(state: &Arc<AppState>, play_id: i64, entry_id: i64) {
    let state = Arc::clone(state);
    tokio::spawn(async move {
        if !enabled(&state).await {
            return;
        }
        if let Err(e) = start(&state, play_id, entry_id).await {
            warn!(play_id, entry_id, "youtube history: {e:#}");
        }
    });
}

/// Play `play_id` reported more listening.
pub fn play_progressed(state: &Arc<AppState>, play_id: i64) {
    let state = Arc::clone(state);
    tokio::spawn(async move {
        if !enabled(&state).await {
            return;
        }
        if let Err(e) = progress(&state, play_id).await {
            warn!(play_id, "youtube history: {e:#}");
        }
    });
}

async fn start(state: &Arc<AppState>, play_id: i64, entry_id: i64) -> anyhow::Result<()> {
    let seed = radio::find_seed(state, &[entry_id], youtube_api::SOURCE, |id| {
        match_video_url(id).map(str::to_string)
    })
    .await?;
    let Some((_, _, video_id)) = seed else {
        return Ok(());
    };
    let answer = post(
        "/history/start",
        json!({ "key": play_id.to_string(), "video_id": video_id }),
    )
    .await?;
    match answer {
        Some(a) if a["resumed"] == true => {}
        Some(a) => {
            if a["recorded"] == true {
                info!(play_id, video_id, histories = %a["histories"], "youtube history: play recorded");
            }
            if a["reasons"].as_object().is_some_and(|r| !r.is_empty()) {
                debug!(play_id, video_id, reasons = %a["reasons"], "youtube history: not recorded in");
            }
        }
        None => {}
    }
    Ok(())
}

async fn progress(state: &Arc<AppState>, play_id: i64) -> anyhow::Result<()> {
    let Some(listened) = state.db.play_listened(play_id).await? else {
        return Ok(());
    };
    // `None`: not a play the helper started (no YouTube video, or it
    // restarted since).
    post(
        "/history/progress",
        json!({ "key": play_id.to_string(), "listened_seconds": listened }),
    )
    .await?;
    Ok(())
}

/// POSTs `body` to the helper's `path`: its answer, or `None` for a 404.
async fn post(path: &str, body: Value) -> anyhow::Result<Option<Value>> {
    let url = format!("{}{path}", youtube_radio::helper_url()?);
    let resp = youtube_radio::http()
        .post(&url)
        .json(&body)
        .send()
        .await
        .with_context(|| format!("asking the ytmusicapi helper: {url}"))?;
    let status = resp.status();
    if status == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if !status.is_success() {
        let text = resp.text().await.unwrap_or_default();
        bail!("ytmusicapi helper: {url}: {status}: {}", text.trim());
    }
    Ok(Some(
        resp.json().await.context("ytmusicapi helper: bad JSON")?,
    ))
}
