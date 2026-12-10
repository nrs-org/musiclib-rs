//! YouTube recommendations, read through the ytmusicapi helper
//! (`YTMUSICAPI_SERVER_URL`, `src/bin/ytmusicapi_server.py`), which speaks
//! InnerTube, YouTube's own API. Two radios, each answered as `radio`
//! describes, from the first seed with a YouTube video source in its
//! identity component:
//!
//! - `POST /api/radio/ytmusic`: YouTube Music's radio ("Start radio") of the
//!   seed's video. When no seed has one, the signed-in account's Supermix
//!   instead (`seed.entry_id` is then null). Signed in when the helper has
//!   `YTMUSIC_AUTH_FILE`.
//! - `POST /api/radio/youtube`: youtube.com's Mix of the seed's video (the
//!   playlist its watch page autoplays), then the watch page's related
//!   videos. Those aren't all music, so they count only when the library
//!   has them and are never imported. Signed in with the helper's YouTube
//!   cookies (`YOUTUBE_COOKIES_FILE`).
//!
//! `seed` is `{"entry_id", "url", "playlist_id", "title"}`, and
//! `personalized` says whether YouTube shaped the answer for the account
//! (see the helper's docs for signing in). Signed out (or with the
//! `signed_in` option off), a seed without a video gets nothing. The
//! `related` option off drops youtube.com's related videos; `fallback` off,
//! the Supermix.
//!
//! Answers are cached per radio and seed for `CACHE_TTL`. Nothing plays
//! anywhere: the helper only reads what YouTube would play.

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

const CACHE_TTL: Duration = Duration::from_secs(3600);
/// How long an answer read signed out, though asked signed in, is kept.
const SIGNED_OUT_TTL: Duration = Duration::from_secs(120);
const HELPER_TIMEOUT: Duration = Duration::from_secs(30);
/// Tracks asked of the helper per radio.
const RADIO_LENGTH: usize = 50;
/// The cache key (and helper path) for the account's Supermix.
const SUPERMIX: &str = "supermix";

/// Which YouTube.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Flavor {
    Music,
    Web,
}

impl Flavor {
    fn of(path: &str) -> Option<Self> {
        match path {
            "/api/radio/ytmusic" => Some(Self::Music),
            "/api/radio/youtube" => Some(Self::Web),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Music => "ytmusic",
            Self::Web => "youtube",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Music => "YouTube Music radio",
            Self::Web => "YouTube mix",
        }
    }

    /// The helper path for seed `key` (a video id, or `SUPERMIX`), signed
    /// out when `signed_in` is false.
    fn helper_path(self, key: &str, signed_in: bool) -> String {
        let path = match (self, key) {
            (Self::Music, SUPERMIX) => format!("/mixes/{SUPERMIX}?limit={RADIO_LENGTH}"),
            (Self::Music, video) => format!("/radio/{video}?limit={RADIO_LENGTH}"),
            (Self::Web, video) => format!("/youtube/next/{video}?"),
        };
        if signed_in {
            path
        } else {
            format!("{path}&signed_out=1")
        }
    }
}

pub fn handles(path: &str) -> bool {
    Flavor::of(path).is_some()
}

pub async fn route(
    state: &Arc<AppState>,
    path: &str,
    method: &Method,
    body: Bytes,
) -> HyperResponse {
    let flavor = Flavor::of(path).expect("handles() checked the path");
    radio::route(flavor.name(), method, &body, |req| {
        recommend(state, flavor, req)
    })
    .await
}

/// The helper's `/radio`, `/mixes/<id>` and `/youtube/next` answer.
#[derive(Clone, Debug, Deserialize)]
struct Watch {
    playlist_id: Option<String>,
    title: Option<String>,
    #[serde(default)]
    personalized: bool,
    tracks: Vec<WatchTrack>,
    /// youtube.com's related videos: counted, never imported.
    #[serde(default)]
    related: Vec<WatchTrack>,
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
        let track = |t: &WatchTrack, import| RadioTrack {
            url: video_url(&t.video_id),
            name: t.title.clone(),
            artists: t.artists.clone(),
            album: t.album.clone(),
            import,
        };
        self.tracks
            .iter()
            .map(|t| track(t, true))
            .chain(self.related.iter().map(|t| track(t, false)))
            .collect()
    }
}

/// Answers by radio, seed video id (or `SUPERMIX`) and whether signed in,
/// with when they were read.
type WatchCache = HashMap<(Flavor, String, bool), (Instant, Arc<Watch>)>;

static CACHE: LazyLock<Mutex<WatchCache>> = LazyLock::new(|| Mutex::new(HashMap::new()));

async fn recommend(
    state: &Arc<AppState>,
    flavor: Flavor,
    req: RadioRequest,
) -> anyhow::Result<Value> {
    let signed_in = req.options.signed_in;
    let seed = radio::find_seed(state, &req.seeds, youtube_api::SOURCE, |id| {
        match_video_url(id).map(str::to_string)
    })
    .await?;
    let (seed_entry, seed_url, watch) = match seed {
        Some((entry, url, video_id)) => {
            (Some(entry), url, fetch(flavor, &video_id, signed_in).await?)
        }
        // The Supermix is the account's: no fallback signed out.
        None if flavor == Flavor::Web || !req.options.fallback || !signed_in => {
            return Ok(no_seed());
        }
        None => match fetch(flavor, SUPERMIX, true).await {
            Ok(watch) => {
                let url = watch.playlist_id.as_deref().map_or_else(
                    || "supermix".to_string(),
                    |id| format!("https://music.youtube.com/watch?list={id}"),
                );
                (None, url, watch)
            }
            Err(e) if e.downcast_ref::<NotSignedIn>().is_some() => return Ok(no_seed()),
            Err(e) => return Err(e),
        },
    };
    let mut tracks = watch.radio_tracks();
    if !req.options.related {
        tracks.retain(|t| t.import);
    }
    radio::answer(
        state,
        &radio::Source {
            provider: youtube_api::SOURCE,
            label: flavor.label(),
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

fn no_seed() -> Value {
    json!({
        "seed": null, "entries": [], "tracks": [], "importing": 0, "personalized": false,
    })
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

/// Forgets every cached answer: the account they were read with changed.
pub(crate) fn clear_cache() {
    CACHE.lock().unwrap().clear();
}

/// `flavor`'s answer for video `key` (or the Supermix when `key` is
/// `SUPERMIX`), from the cache or the helper.
async fn fetch(flavor: Flavor, key: &str, signed_in: bool) -> anyhow::Result<Arc<Watch>> {
    let cache_key = (flavor, key.to_string(), signed_in);
    {
        let mut cache = CACHE.lock().unwrap();
        cache.retain(|_, (at, _)| at.elapsed() < CACHE_TTL);
        if let Some((_, hit)) = cache.get(&cache_key) {
            return Ok(Arc::clone(hit));
        }
    }
    let base = helper_url()?;
    let url = format!("{base}{}", flavor.helper_path(key, signed_in));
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
        radio = flavor.name(),
        seed = key,
        tracks = watch.tracks.len(),
        related = watch.related.len(),
        personalized = watch.personalized,
        "youtube radio read"
    );
    // Asked signed in but answered signed out: no account, or the helper's
    // login went stale (it copies it again), so keep this one only briefly.
    let read_at = if signed_in && !watch.personalized {
        Instant::now() - (CACHE_TTL - SIGNED_OUT_TTL)
    } else {
        Instant::now()
    };
    CACHE
        .lock()
        .unwrap()
        .insert(cache_key, (read_at, Arc::clone(&watch)));
    Ok(watch)
}

pub(crate) fn helper_url() -> anyhow::Result<String> {
    std::env::var("YTMUSICAPI_SERVER_URL")
        .ok()
        .filter(|u| !u.is_empty())
        .map(|u| u.trim_end_matches('/').to_string())
        .ok_or_else(|| anyhow!("YTMUSICAPI_SERVER_URL isn't set"))
}

pub(crate) fn http() -> &'static reqwest::Client {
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

    #[test]
    fn related_videos_follow_the_mix_and_are_never_imported() {
        let watch: Watch = serde_json::from_value(json!({
            "playlist_id": "RDCox0e2IbeGg", "title": "Mix", "personalized": true,
            "tracks": [{ "video_id": "UPazVxsOvZI", "title": "UIKOUSEN", "artists": ["しぐれうい"] }],
            "related": [{ "video_id": "B9fiH0r6GDs", "title": "a clip", "artists": [] }]
        }))
        .unwrap();
        let tracks = watch.radio_tracks();
        assert_eq!(
            tracks
                .iter()
                .map(|t| (t.url.as_str(), t.import))
                .collect::<Vec<_>>(),
            [
                ("https://youtu.be/UPazVxsOvZI", true),
                ("https://youtu.be/B9fiH0r6GDs", false)
            ]
        );
    }
}
