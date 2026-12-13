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
//! `plays` calls `play_started` and `play_progressed` after each report it
//! stores; both work in the background, and a failure is only logged.
//!
//! - `GET /api/youtube/playback`: `{"mode", "signed_in", "history"}`.
//! - `PUT /api/youtube/playback` `{"mode"}`: one of `Mode`'s names.

use std::{sync::Arc, time::Duration};

use anyhow::{Context as _, bail};
use hyper::{Method, StatusCode};
use musiclib_rs::providers::backends::youtube_api::{self, canonicalize::match_video_url};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tracing::{debug, info, warn};

use crate::{
    playback::YoutubeList,
    radio,
    respond::{self, HyperResponse},
    state::AppState,
    youtube_radio,
};

const PATH: &str = "/api/youtube/playback";
/// The `setting` holding the `Mode`.
const SETTING: &str = "youtube_playback";

/// Whether the embed plays signed in, and whether plays are reported to
/// the account's histories.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    SignedOut,
    SignedOutHistory,
    /// How the player worked before it reported history.
    #[default]
    SignedIn,
    SignedInHistory,
}

impl Mode {
    fn signed_in(self) -> bool {
        matches!(self, Self::SignedIn | Self::SignedInHistory)
    }

    fn history(self) -> bool {
        matches!(self, Self::SignedOutHistory | Self::SignedInHistory)
    }

    fn name(self) -> String {
        serde_json::to_value(self)
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))
            .expect("a unit variant serializes to its name")
    }

    fn answer(self) -> Value {
        json!({ "mode": self, "signed_in": self.signed_in(), "history": self.history() })
    }
}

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

async fn mode(state: &AppState) -> Mode {
    match state.db.setting(SETTING).await {
        Ok(Some(value)) => serde_json::from_value(Value::String(value)).unwrap_or_default(),
        Ok(None) => Mode::default(),
        Err(e) => {
            warn!("reading the {SETTING} setting: {e}");
            Mode::default()
        }
    }
}

async fn enabled(state: &AppState) -> bool {
    mode(state).await.history()
}

/// What a play's progress report says of the watching, for YouTube's watch
/// time (see `plays`).
#[derive(Debug, Default, Deserialize)]
pub struct Watch {
    /// `[from, to]` positions heard since the last report; `None` from a
    /// client that doesn't say (the helper then counts the time heard).
    #[serde(default)]
    pub segments: Option<Vec<[f64; 2]>>,
    #[serde(default)]
    pub position: Option<f64>,
    /// The play's last report: it ended, was skipped or stopped.
    #[serde(default, rename = "final")]
    pub is_final: bool,
}

/// Play `play_id` of `entry_id` started (or resumed on another device),
/// queued from `list` if a YouTube playlist.
pub fn play_started(state: &Arc<AppState>, play_id: i64, entry_id: i64, list: Option<YoutubeList>) {
    let state = Arc::clone(state);
    tokio::spawn(async move {
        if !enabled(&state).await {
            return;
        }
        if let Err(e) = start(&state, play_id, entry_id, list).await {
            warn!(play_id, entry_id, "youtube history: {e:#}");
        }
    });
}

/// Play `play_id` reported more listening.
pub fn play_progressed(state: &Arc<AppState>, play_id: i64, watch: Watch) {
    let state = Arc::clone(state);
    tokio::spawn(async move {
        if !enabled(&state).await {
            return;
        }
        if let Err(e) = progress(&state, play_id, watch).await {
            warn!(play_id, "youtube history: {e:#}");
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
    fn modes_round_trip_by_name_and_say_what_they_do() {
        for (name, signed_in, history) in [
            ("signed_out", false, false),
            ("signed_out_history", false, true),
            ("signed_in", true, false),
            ("signed_in_history", true, true),
        ] {
            let mode: Mode = serde_json::from_value(Value::String(name.into())).unwrap();
            assert_eq!(mode.name(), name);
            assert_eq!((mode.signed_in(), mode.history()), (signed_in, history));
        }
        assert_eq!(Mode::default(), Mode::SignedIn);
    }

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
