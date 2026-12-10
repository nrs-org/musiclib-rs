//! YouTube Music radio as the player's recommendations, read through the
//! ytmusicapi helper (`YTMUSICAPI_SERVER_URL`, `src/bin/ytmusicapi_server.py`),
//! which speaks YouTube Music's InnerTube API.
//!
//! - `POST /api/radio/youtube`: the radio ("Start radio") of the first seed
//!   with a YouTube video source in its identity component, answered as
//!   `radio` describes. When no seed has one, the signed-in account's
//!   Supermix instead (`seed.entry_id` is then null). `seed` is
//!   `{"entry_id", "url", "playlist_id", "title"}`, and `personalized` says
//!   whether YouTube shaped it for the account: the helper is signed in
//!   when it has `YTMUSIC_AUTH_FILE` (see its docs). Signed out, a seed
//!   without a video gets no radio.
//!
//! Radios are cached per seed for `CACHE_TTL`. Nothing plays anywhere: the
//! helper only reads the watch queue YouTube would play.

use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, Mutex, OnceLock},
    time::{Duration, Instant},
};

use anyhow::{Context as _, anyhow, bail};
use bytes::Bytes;
use hyper::Method;
use musiclib_rs::providers::backends::youtube_api::{
    self,
    canonicalize::{match_video_url, video_url},
};
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::info;

use crate::{
    radio::{self, RadioRequest, RadioTrack},
    respond::HyperResponse,
    state::AppState,
};

const PATH: &str = "/api/radio/youtube";
const CACHE_TTL: Duration = Duration::from_secs(3600);
const HELPER_TIMEOUT: Duration = Duration::from_secs(30);
/// Tracks asked of the helper per radio.
const RADIO_LENGTH: usize = 50;
/// The cache key (and helper path) for the account's Supermix.
const SUPERMIX: &str = "supermix";

pub fn handles(path: &str) -> bool {
    path == PATH
}

pub async fn route(state: &Arc<AppState>, method: &Method, body: Bytes) -> HyperResponse {
    radio::route("youtube", method, &body, |req| recommend(state, req)).await
}

/// The helper's `/radio` and `/mixes/<id>` answer.
#[derive(Clone, Debug, Deserialize)]
struct Watch {
    playlist_id: Option<String>,
    title: Option<String>,
    #[serde(default)]
    personalized: bool,
    tracks: Vec<WatchTrack>,
}

#[derive(Clone, Debug, Deserialize)]
struct WatchTrack {
    video_id: String,
    title: Option<String>,
    #[serde(default)]
    artists: Vec<String>,
    album: Option<String>,
}

impl Watch {
    fn radio_tracks(&self) -> Vec<RadioTrack> {
        self.tracks
            .iter()
            .map(|t| RadioTrack {
                url: video_url(&t.video_id),
                name: t.title.clone(),
                artists: t.artists.clone(),
                album: t.album.clone(),
            })
            .collect()
    }
}

/// Radios by seed video id (or `SUPERMIX`), with when they were read.
type WatchCache = HashMap<String, (Instant, Arc<Watch>)>;

static CACHE: LazyLock<Mutex<WatchCache>> = LazyLock::new(|| Mutex::new(HashMap::new()));

async fn recommend(state: &Arc<AppState>, req: RadioRequest) -> anyhow::Result<Value> {
    let seed = radio::find_seed(state, &req.seeds, youtube_api::SOURCE, |id| {
        match_video_url(id).map(str::to_string)
    })
    .await?;
    let (seed_entry, seed_url, watch) = match seed {
        Some((entry, url, video_id)) => (Some(entry), url, fetch(&video_id).await?),
        None => match fetch(SUPERMIX).await {
            Ok(watch) => {
                let url = watch.playlist_id.as_deref().map_or_else(
                    || "supermix".to_string(),
                    |id| format!("https://music.youtube.com/watch?list={id}"),
                );
                (None, url, watch)
            }
            Err(e) if e.downcast_ref::<NotSignedIn>().is_some() => {
                return Ok(json!({
                    "seed": null, "entries": [], "tracks": [], "importing": 0,
                    "personalized": false,
                }));
            }
            Err(e) => return Err(e),
        },
    };
    let tracks = watch.radio_tracks();
    radio::answer(
        state,
        &radio::Source {
            provider: youtube_api::SOURCE,
            label: "YouTube radio",
        },
        &tracks,
        seed_entry,
        &seed_url,
        &req,
        json!({
            "seed": {
                "entry_id": seed_entry,
                "url": seed_url,
                "playlist_id": watch.playlist_id,
                "title": watch.title,
            },
            "personalized": watch.personalized,
        }),
    )
    .await
}

/// The helper answered 404 for the Supermix: it has no account.
#[derive(Debug)]
struct NotSignedIn;

impl std::fmt::Display for NotSignedIn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the ytmusicapi helper is not signed in")
    }
}

impl std::error::Error for NotSignedIn {}

/// The radio of video `key`, or the Supermix when `key` is `SUPERMIX`,
/// from the cache or the helper.
async fn fetch(key: &str) -> anyhow::Result<Arc<Watch>> {
    {
        let mut cache = CACHE.lock().unwrap();
        cache.retain(|_, (at, _)| at.elapsed() < CACHE_TTL);
        if let Some((_, hit)) = cache.get(key) {
            return Ok(Arc::clone(hit));
        }
    }
    let base = helper_url()?;
    let url = if key == SUPERMIX {
        format!("{base}/mixes/{SUPERMIX}?limit={RADIO_LENGTH}")
    } else {
        format!("{base}/radio/{key}?limit={RADIO_LENGTH}")
    };
    let resp = http()
        .get(&url)
        .send()
        .await
        .with_context(|| format!("asking the ytmusicapi helper for {url}"))?;
    let status = resp.status();
    if key == SUPERMIX && status == reqwest::StatusCode::NOT_FOUND {
        return Err(NotSignedIn.into());
    }
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        bail!("ytmusicapi helper: {url}: {status}: {}", body.trim());
    }
    let watch: Arc<Watch> = Arc::new(resp.json().await.context("ytmusicapi helper: bad JSON")?);
    info!(
        seed = key,
        tracks = watch.tracks.len(),
        personalized = watch.personalized,
        "youtube radio read"
    );
    CACHE
        .lock()
        .unwrap()
        .insert(key.to_string(), (Instant::now(), Arc::clone(&watch)));
    Ok(watch)
}

fn helper_url() -> anyhow::Result<String> {
    std::env::var("YTMUSICAPI_SERVER_URL")
        .ok()
        .filter(|u| !u.is_empty())
        .map(|u| u.trim_end_matches('/').to_string())
        .ok_or_else(|| anyhow!("YTMUSICAPI_SERVER_URL isn't set"))
}

fn http() -> &'static reqwest::Client {
    static HTTP: OnceLock<reqwest::Client> = OnceLock::new();
    HTTP.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(HELPER_TIMEOUT)
            .build()
            .expect("reqwest client")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watch_tracks_become_canonical_video_urls() {
        let watch: Watch = serde_json::from_value(json!({
            "playlist_id": "RDAMVMWHdL2vstvL8",
            "title": null,
            "personalized": false,
            "tracks": [{
                "video_id": "_2vmbQVLNjc", "title": "Matasaburo", "artists": ["Yorushika"],
                "album": "Magic Lantern", "video_type": "MUSIC_VIDEO_TYPE_ATV"
            }]
        }))
        .unwrap();
        let tracks = watch.radio_tracks();
        assert_eq!(tracks[0].url, "https://youtu.be/_2vmbQVLNjc");
        assert_eq!(match_video_url(&tracks[0].url), Some("_2vmbQVLNjc"));
        assert_eq!(tracks[0].artists, ["Yorushika"]);
    }
}
