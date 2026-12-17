//! YouTube recommendations, read through the ytmusicapi helper
//! (`YTMUSICAPI_SERVER_URL`, `src/bin/ytmusicapi_server.py`), which speaks
//! InnerTube, YouTube's own API. The part both servers share: which radio,
//! the helper's answer (cached), and finding the seed. The PC server
//! (`bin/server/youtube_radio.rs`) imports what the library lacks; the edge
//! only matches (`route_matching_only`). See that file for the endpoints.
//!
//! On the edge the helper's requests leave from a phone (`YT_RELAY_URL`,
//! docs/plan-yt-relay.md); nothing here changes for that.

use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, Mutex, OnceLock},
    time::{Duration, Instant},
};

use anyhow::{Context as _, anyhow, bail};
use hyper::{Method, StatusCode};
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::{info, warn};

use super::{
    radio::{RadioRequest, RadioTrack, find_seed, in_library, pick_entries},
    respond::{self, HyperResponse},
};
use crate::musicdb::MusicDb;
use crate::providers::backends::youtube_api::{
    self,
    canonicalize::{match_video_url, video_url},
};

pub const SOURCE: &str = youtube_api::SOURCE;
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
pub enum Flavor {
    Music,
    Web,
}

impl Flavor {
    pub fn of(path: &str) -> Option<Self> {
        match path {
            "/api/radio/ytmusic" => Some(Self::Music),
            "/api/radio/youtube" => Some(Self::Web),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Music => "ytmusic",
            Self::Web => "youtube",
        }
    }

    pub fn label(self) -> &'static str {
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
            (Self::Web, video) => format!("/youtube/next/{video}?want={RADIO_LENGTH}"),
        };
        if signed_in {
            path
        } else {
            format!("{path}&signed_out=1")
        }
    }
}

/// Whether a helper is configured here (`YTMUSICAPI_SERVER_URL`).
pub fn configured() -> bool {
    helper_url().is_ok()
}

/// Whether `path` is one of the YouTube radios.
pub fn handles(path: &str) -> bool {
    Flavor::of(path).is_some()
}

/// The helper's `/radio`, `/mixes/<id>` and `/youtube/next` answer.
#[derive(Clone, Debug, Deserialize)]
pub struct Watch {
    pub playlist_id: Option<String>,
    pub title: Option<String>,
    #[serde(default)]
    pub personalized: bool,
    pub tracks: Vec<WatchTrack>,
    /// youtube.com's related videos: counted, never imported.
    #[serde(default)]
    pub related: Vec<WatchTrack>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct WatchTrack {
    pub video_id: String,
    pub title: Option<String>,
    #[serde(default)]
    pub artists: Vec<String>,
    pub album: Option<String>,
}

impl Watch {
    pub fn radio_tracks(&self) -> Vec<RadioTrack> {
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

/// A radio's starting point and what the helper answered for it.
pub struct Started {
    /// The seed's library entry; none for the Supermix.
    pub entry: Option<i64>,
    pub url: String,
    pub watch: Arc<Watch>,
}

impl Started {
    /// The answer's `seed` and `personalized` fields.
    pub fn fields(&self) -> Value {
        json!({
            "seed": {
                "entry_id": self.entry,
                "url": self.url,
                "playlist_id": self.watch.playlist_id,
                "title": self.watch.title,
            },
            "personalized": self.watch.personalized,
        })
    }

    /// The radio's tracks, without youtube.com's related videos unless
    /// `req` wants them.
    pub fn tracks(&self, req: &RadioRequest) -> Vec<RadioTrack> {
        let mut tracks = self.watch.radio_tracks();
        if !req.options.related {
            tracks.retain(|t| t.import);
        }
        tracks
    }
}

/// Starts `flavor`'s radio from the first seed with a YouTube video
/// source, or else the account's Supermix; `None` when neither applies.
pub async fn start(
    db: &MusicDb,
    flavor: Flavor,
    req: &RadioRequest,
) -> anyhow::Result<Option<Started>> {
    let signed_in = req.options.signed_in;
    let seed = find_seed(db, &req.seeds, SOURCE, |id| {
        match_video_url(id).map(str::to_string)
    })
    .await?;
    Ok(match seed {
        Some((entry, url, video_id)) => Some(Started {
            entry: Some(entry),
            url,
            watch: fetch(flavor, &video_id, signed_in).await?,
        }),
        // The Supermix is the account's: no fallback signed out.
        None if flavor == Flavor::Web || !req.options.fallback || !signed_in => None,
        None => match fetch(flavor, SUPERMIX, true).await {
            Ok(watch) => {
                let url = watch.playlist_id.as_deref().map_or_else(
                    || "supermix".to_string(),
                    |id| format!("https://music.youtube.com/watch?list={id}"),
                );
                Some(Started {
                    entry: None,
                    url,
                    watch,
                })
            }
            Err(e) if e.downcast_ref::<NotSignedIn>().is_some() => None,
            Err(e) => return Err(e),
        },
    })
}

/// The answer when no seed fits.
pub fn no_seed() -> Value {
    json!({
        "seed": null, "entries": [], "tracks": [], "importing": 0, "personalized": false,
    })
}

/// `POST /api/radio/ytmusic` and `/youtube` for the edge: the radio is
/// matched to the library only. The edge database is a snapshot the PC
/// replaces, so a track the library lacks is never saved or imported here
/// (`import` is ignored); the answer has the PC server's shape.
pub async fn route_matching_only(
    db: &MusicDb,
    flavor: Flavor,
    method: &Method,
    body: &[u8],
) -> HyperResponse {
    if *method != Method::POST {
        return respond::method_not_allowed();
    }
    let req: RadioRequest = match serde_json::from_slice(body) {
        Ok(r) => r,
        Err(e) => {
            return respond::error(StatusCode::BAD_REQUEST, "invalid_input", &e.to_string());
        }
    };
    match answer_matching_only(db, flavor, &req).await {
        Ok(v) => respond::json(StatusCode::OK, v),
        Err(e) => {
            warn!("{} radio: {e:#}", flavor.name());
            respond::error(StatusCode::BAD_GATEWAY, "radio_failed", &format!("{e:#}"))
        }
    }
}

async fn answer_matching_only(
    db: &MusicDb,
    flavor: Flavor,
    req: &RadioRequest,
) -> anyhow::Result<Value> {
    let Some(started) = start(db, flavor, req).await? else {
        return Ok(no_seed());
    };
    let tracks = started.tracks(req);
    let found = in_library(db, SOURCE, &tracks).await?;
    let entries = pick_entries(db, &tracks, &found, started.entry, req).await?;
    let listed: Vec<Value> = tracks
        .iter()
        .map(|t| json!({ "entry_id": found.get(&t.url), "stub": false, "track": t }))
        .collect();
    let mut body = json!({ "entries": entries, "tracks": listed, "importing": 0 });
    if let (Some(body), Value::Object(fields)) = (body.as_object_mut(), started.fields()) {
        body.extend(fields);
    }
    Ok(body)
}

/// The helper answered 404 for the Supermix: it has no account.
#[derive(Debug)]
pub struct NotSignedIn;

impl std::fmt::Display for NotSignedIn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the ytmusicapi helper is not signed in")
    }
}

impl std::error::Error for NotSignedIn {}

/// Answers by radio, seed video id (or `SUPERMIX`) and whether signed in,
/// with when they were read.
type WatchCache = HashMap<(Flavor, String, bool), (Instant, Arc<Watch>)>;

static CACHE: LazyLock<Mutex<WatchCache>> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// Forgets every cached answer: the account they were read with changed.
pub fn clear_cache() {
    CACHE.lock().unwrap().clear();
}

/// `flavor`'s answer for video `key` (or the Supermix when `key` is
/// `SUPERMIX`), from the cache or the helper.
pub async fn fetch(flavor: Flavor, key: &str, signed_in: bool) -> anyhow::Result<Arc<Watch>> {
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

pub fn helper_url() -> anyhow::Result<String> {
    std::env::var("YTMUSICAPI_SERVER_URL")
        .ok()
        .filter(|u| !u.is_empty())
        .map(|u| u.trim_end_matches('/').to_string())
        .ok_or_else(|| anyhow!("YTMUSICAPI_SERVER_URL isn't set"))
}

pub fn http() -> &'static reqwest::Client {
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
