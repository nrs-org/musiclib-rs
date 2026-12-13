//! How the player uses YouTube: whether its embed plays signed in, and
//! whether the player's plays go to the YouTube account's youtube.com and
//! YouTube Music histories, which each recommend from their own.
//!
//! The embed plays signed in when the browser lets it use its youtube.com
//! login (Premium, and YouTube's own history from the embed), or signed out
//! from `youtube-nocookie.com` (no login, so ads may show). Separately, each
//! play of a track with a YouTube video source can be reported to the
//! ytmusicapi helper (`/history/*`, see `src/bin/ytmusicapi_server.py`),
//! which sends each history the pings its own web player sends, signed in
//! with the helper's account, whichever source the device played. With a
//! signed-in embed on the same Premium account that can stop the embed:
//! YouTube takes the pings for the account playing somewhere else.
//!
//! `plays` calls `report` after storing a live play or progress update.
//! Reporting runs in the background and a failure is only logged.
//!
//! - `GET /api/youtube/playback`: `{"mode", "signed_in", "history"}`.
//! - `PUT /api/youtube/playback` `{"mode"}`: one of `Mode`'s names.

use std::{sync::Arc, time::Duration};

use anyhow::{Context as _, bail};
use hyper::{Method, StatusCode};
use musiclib_rs::player::{
    plays::{Event, Watch},
    youtube::{Mode, PATH, SETTING, mode},
};
use musiclib_rs::providers::backends::youtube_api::{self, canonicalize::match_video_url};
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::{debug, info, warn};

use crate::{
    playback::YoutubeList,
    radio,
    respond::{self, HyperResponse},
    state::AppState,
    youtube_radio,
};

pub fn handles(path: &str) -> bool {
    path == PATH
}

pub async fn route(state: &Arc<AppState>, method: &Method, body: &[u8]) -> HyperResponse {
    #[derive(Deserialize)]
    struct Body {
        mode: Mode,
    }
    match *method {
        Method::GET => respond::json(StatusCode::OK, mode(state).await.answer()),
        Method::PUT => {
            let Ok(Body { mode }) = serde_json::from_slice(body) else {
                return respond::error(
                    StatusCode::BAD_REQUEST,
                    "invalid_input",
                    "expected {\"mode\": \"signed_out\" | \"signed_out_history\" | \"signed_in\" | \"signed_in_history\"}",
                );
            };
            match state.db.set_setting(SETTING, &mode.name()).await {
                Ok(()) => respond::json(StatusCode::OK, mode.answer()),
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
    mode(state).await.history()
}

/// Only the primary server reports live plays to the account.
pub fn report(state: &Arc<AppState>, event: Event) {
    let state = Arc::clone(state);
    tokio::spawn(async move {
        if !enabled(&state).await {
            return;
        }
        match event {
            Event::Started {
                play_id,
                entry_id,
                list,
            } => {
                if let Err(e) = start(&state, play_id, entry_id, list).await {
                    warn!(play_id, entry_id, "youtube history: {e:#}");
                }
            }
            Event::Progressed { play_id, watch } => {
                if let Err(e) = progress(&state, play_id, watch).await {
                    warn!(play_id, "youtube history: {e:#}");
                }
            }
        }
    });
}

async fn start(
    state: &Arc<AppState>,
    play_id: i64,
    entry_id: i64,
    list: Option<YoutubeList>,
) -> anyhow::Result<()> {
    let seed = radio::find_seed(state, &[entry_id], youtube_api::SOURCE, |id| {
        match_video_url(id).map(str::to_string)
    })
    .await?;
    let Some((_, _, video_id)) = seed else {
        return Ok(());
    };
    let answer = post(
        "/history/start",
        json!({ "key": play_id.to_string(), "video_id": video_id, "list": list }),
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

async fn progress(state: &Arc<AppState>, play_id: i64, watch: Watch) -> anyhow::Result<()> {
    let Some(listened) = state.db.play_listened(play_id).await? else {
        return Ok(());
    };
    // `None`: not a play the helper started (no YouTube video, or it
    // restarted since).
    post(
        "/history/progress",
        json!({
            "key": play_id.to_string(),
            "listened_seconds": listened,
            "segments": watch.segments,
            "position": watch.position,
            "final": watch.is_final,
        }),
    )
    .await?;
    Ok(())
}

/// POSTs `body` to the helper's `path`: its answer, or `None` for a 404.
async fn post(path: &str, body: Value) -> anyhow::Result<Option<Value>> {
    let url = format!("{}{path}", youtube_radio::helper_url()?);
    let resp = youtube_radio::http()
        .post(&url)
        // A progress report may wait on its start (`START_WAIT` there).
        .timeout(Duration::from_secs(60))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watch_reports_parse_with_and_without_details() {
        let w: Watch = serde_json::from_str(
            r#"{"segments": [[0, 10.5], [42, 50]], "position": 50, "final": true}"#,
        )
        .unwrap();
        assert_eq!(w.segments, Some(vec![[0.0, 10.5], [42.0, 50.0]]));
        assert_eq!(w.position, Some(50.0));
        assert!(w.is_final);

        // An older client's report says nothing of the watching.
        let w: Watch = serde_json::from_str("{}").unwrap();
        assert_eq!(w.segments, None);
        assert_eq!(w.position, None);
        assert!(!w.is_final);
    }
}
