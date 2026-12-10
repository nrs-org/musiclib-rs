//! Spotify radio as the player's recommendations, read from a Spotify
//! Soloist daemon (<https://developer.spotify.com/documentation/soloist>).
//!
//! Spotify's Web API recommendations endpoint is closed to new apps, but a
//! Connect device can play a track's station (`spotify:station:track:<id>`)
//! and Soloist shows its queue: about 50 tracks, there within a second. A
//! harvest plays the station, pauses at once (nothing is heard) and reads
//! the queue through `soloist ctl`. Harvests run one at a time and are
//! cached per seed for `CACHE_TTL`.
//!
//! Playing the station takes the account's playback from whichever device
//! had it (Spotify allows one stream per account), the player's own Spotify
//! engine included: the frontend takes it back afterwards.
//!
//! - `POST /api/radio/spotify`: the station of the first seed with a
//!   Spotify track source in its identity component, answered as `radio`
//!   describes (`seed` is `{"entry_id", "url"}`), plus `harvested`: whether
//!   this request played the station on Soloist (and so took the account's
//!   playback) rather than hitting the cache.
//!
//! Configuration: `SOLOIST_BIN` (default `soloist`) and `SOLOIST_WS`
//! (`ADDR:PORT`, passed as `ctl -w`; unset, ctl finds the daemon through
//! its data directory).

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, Instant},
};

use anyhow::{Context as _, anyhow, bail};
use bytes::Bytes;
use hyper::Method;
use musiclib_rs::providers::backends::spotify::{self, canonicalize::match_track_url};
use serde_json::{Value, json};
use tracing::info;

use crate::{
    radio::{self, RadioRequest, RadioTrack},
    respond::HyperResponse,
    state::AppState,
};

const PATH: &str = "/api/radio/spotify";
const CACHE_TTL: Duration = Duration::from_secs(6 * 3600);
/// How long a harvest waits for the station's queue to load.
const LOAD_TIMEOUT: Duration = Duration::from_secs(10);
const POLL_INTERVAL: Duration = Duration::from_millis(300);
const CTL_TIMEOUT: Duration = Duration::from_secs(8);
const QUEUE_LIMIT: &str = "100";

pub fn handles(path: &str) -> bool {
    path == PATH
}

pub async fn route(state: &Arc<AppState>, method: &Method, body: Bytes) -> HyperResponse {
    radio::route("spotify", method, &body, |req| recommend(state, req)).await
}

/// Station tracks by seed track id, with when they were read.
type StationCache = HashMap<String, (Instant, Arc<Vec<RadioTrack>>)>;

struct Radio {
    /// Held for a whole harvest: Soloist plays one station at a time.
    harvest: tokio::sync::Mutex<()>,
    cache: Mutex<StationCache>,
}

static RADIO: LazyLock<Radio> = LazyLock::new(|| Radio {
    harvest: tokio::sync::Mutex::new(()),
    cache: Mutex::new(HashMap::new()),
});

async fn recommend(state: &Arc<AppState>, req: RadioRequest) -> anyhow::Result<Value> {
    let seed = radio::find_seed(state, &req.seeds, spotify::SOURCE, |id| {
        match_track_url(id).map(str::to_string)
    })
    .await?;
    let Some((seed_entry, seed_url, seed_id)) = seed else {
        return Ok(json!({
            "seed": null, "entries": [], "tracks": [], "harvested": false, "importing": 0,
        }));
    };
    let (tracks, harvested) = station(&seed_id).await?;
    radio::answer(
        state,
        &radio::Source {
            provider: spotify::SOURCE,
            label: "Spotify radio",
        },
        &tracks,
        Some(seed_entry),
        &seed_url,
        &req,
        json!({
            "seed": { "entry_id": seed_entry, "url": seed_url },
            "harvested": harvested,
        }),
    )
    .await
}

/// The station of track `seed_id`, from the cache or a fresh harvest
/// (`true`).
async fn station(seed_id: &str) -> anyhow::Result<(Arc<Vec<RadioTrack>>, bool)> {
    if let Some(hit) = cached(seed_id) {
        return Ok((hit, false));
    }
    let _harvesting = RADIO.harvest.lock().await;
    // Harvested by whoever held the lock before us?
    if let Some(hit) = cached(seed_id) {
        return Ok((hit, false));
    }
    let tracks = Arc::new(harvest(seed_id).await?);
    info!(
        seed = seed_id,
        tracks = tracks.len(),
        "spotify radio harvested"
    );
    RADIO
        .cache
        .lock()
        .unwrap()
        .insert(seed_id.to_string(), (Instant::now(), Arc::clone(&tracks)));
    Ok((tracks, true))
}

fn cached(seed_id: &str) -> Option<Arc<Vec<RadioTrack>>> {
    let mut cache = RADIO.cache.lock().unwrap();
    cache.retain(|_, (at, _)| at.elapsed() < CACHE_TTL);
    cache.get(seed_id).map(|(_, tracks)| Arc::clone(tracks))
}

/// Plays the station, pauses it straight away, and reads its tracks once
/// the queue has loaded: the same tracks on two polls in a row.
async fn harvest(seed_id: &str) -> anyhow::Result<Vec<RadioTrack>> {
    let uri = format!("spotify:station:track:{seed_id}");
    ctl(&["play", &uri]).await?;
    ctl(&["pause"]).await?;

    let deadline = Instant::now() + LOAD_TIMEOUT;
    let mut last: Vec<RadioTrack> = Vec::new();
    loop {
        let now = ctl_json(&["now"]).await?;
        if now.pointer("/context/uri").and_then(Value::as_str) == Some(uri.as_str()) {
            let queue = ctl_json(&["queue", QUEUE_LIMIT]).await?;
            let tracks = station_tracks(&now, &queue, seed_id);
            if tracks.len() > 1 && tracks == last {
                return Ok(tracks);
            }
            last = tracks;
        }
        if Instant::now() >= deadline {
            if last.is_empty() {
                bail!("the station {uri} did not load in {LOAD_TIMEOUT:?}");
            }
            return Ok(last);
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

/// The station's tracks: the one it started on (unless it's the seed), then
/// what's coming up from the station itself (`context`) or autoplay, not
/// tracks someone queued by hand.
fn station_tracks(now: &Value, queue: &Value, seed_id: &str) -> Vec<RadioTrack> {
    let current = now.get("item").into_iter();
    let upcoming = queue
        .get("upcoming")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|e| {
            matches!(
                e.get("source").and_then(Value::as_str),
                Some("context" | "autoplay")
            )
        })
        .filter_map(|e| e.get("item"));
    let mut seen = HashSet::new();
    current
        .chain(upcoming)
        .filter_map(station_track)
        .filter(|t| match_track_url(&t.url) != Some(seed_id))
        .filter(|t| seen.insert(t.url.clone()))
        .collect()
}

/// A Soloist entity, when it's a Spotify track.
fn station_track(item: &Value) -> Option<RadioTrack> {
    if item.get("entity_type").and_then(Value::as_str) != Some("track") {
        return None;
    }
    let id = item.get("uri")?.as_str()?.strip_prefix("spotify:track:")?;
    let url = spotify::canonicalize::track_url(id);
    match_track_url(&url)?;
    let name_of = |v: &Value| {
        v.pointer("/decorations/identity/name")
            .and_then(Value::as_str)
            .map(str::to_string)
    };
    let deco = item.get("decorations");
    Some(RadioTrack {
        name: name_of(item),
        artists: deco
            .and_then(|d| d.get("creators"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|c| c.get("entity").and_then(name_of))
            .collect(),
        album: deco
            .and_then(|d| d.pointer("/parent/entity"))
            .and_then(name_of),
        url,
        import: true,
    })
}

async fn ctl_json(args: &[&str]) -> anyhow::Result<Value> {
    let mut with_json = args.to_vec();
    with_json.push("--json");
    let out = ctl(&with_json).await?;
    serde_json::from_str(&out).with_context(|| format!("soloist ctl {}: bad JSON", args.join(" ")))
}

/// Runs `soloist ctl <args>`; its stdout.
async fn ctl(args: &[&str]) -> anyhow::Result<String> {
    let bin = std::env::var("SOLOIST_BIN").unwrap_or_else(|_| "soloist".to_string());
    let mut cmd = tokio::process::Command::new(&bin);
    cmd.arg("ctl");
    if let Ok(ws) = std::env::var("SOLOIST_WS") {
        cmd.args(["-w", &ws]);
    }
    cmd.args(args).kill_on_drop(true);
    let what = format!("{bin} ctl {}", args.join(" "));
    let out = tokio::time::timeout(CTL_TIMEOUT, cmd.output())
        .await
        .map_err(|_| anyhow!("{what}: timed out"))?
        .with_context(|| format!("running {what}"))?;
    if !out.status.success() {
        let meaning = match out.status.code() {
            Some(2) => " (cannot reach the daemon: is it running with --ws?)",
            Some(3) => " (server error: is Soloist paired and logged in?)",
            _ => "",
        };
        bail!(
            "{what}: {}{meaning}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entity(id: &str, name: &str, artist: &str) -> Value {
        json!({
            "uri": format!("spotify:track:{id}"),
            "entity_type": "track",
            "decorations": {
                "identity": { "name": name },
                "parent": { "entity": { "uri": "spotify:album:x", "entity_type": "album",
                    "decorations": { "identity": { "name": "Album" } } } },
                "creators": [{ "entity": { "uri": "spotify:artist:y", "entity_type": "artist",
                    "decorations": { "identity": { "name": artist } } } }]
            }
        })
    }

    const SEED: &str = "7MuSmssmfYEaAlZY2lVOCh";
    const A: &str = "27KKiHlfgFRBc8rxcUd0ms";
    const B: &str = "05ynBsJYvykA7zEhNeoaNS";
    const C: &str = "5WMPI2TfjsQJQVRSTMCVBl";

    #[test]
    fn station_tracks_keep_station_order_and_drop_seed_manual_and_repeats() {
        let now = json!({ "item": entity(A, "first", "X") });
        let queue = json!({ "upcoming": [
            { "uid": "1", "source": "context", "item": entity(B, "second", "Y") },
            { "uid": "2", "source": "queue", "item": entity(C, "queued by hand", "Z") },
            { "uid": "3", "source": "context", "item": entity(SEED, "seed", "S") },
            { "uid": "4", "source": "autoplay", "item": entity(A, "first again", "X") },
            { "uid": "5", "source": "context", "item": { "uri": "spotify:episode:e", "entity_type": "episode" } },
            { "uid": "6", "source": "autoplay", "item": entity(C, "third", "Z") },
        ]});
        let tracks = station_tracks(&now, &queue, SEED);
        let urls: Vec<String> = tracks.iter().map(|t| t.url.clone()).collect();
        let expected: Vec<String> = [A, B, C]
            .iter()
            .map(|id| format!("https://open.spotify.com/track/{id}"))
            .collect();
        assert_eq!(urls, expected);
        assert_eq!(tracks[1].name.as_deref(), Some("second"));
        assert_eq!(tracks[1].artists, ["Y"]);
        assert_eq!(tracks[1].album.as_deref(), Some("Album"));
    }

    #[test]
    fn station_starting_on_the_seed_skips_it() {
        let now = json!({ "item": entity(SEED, "seed", "S") });
        let queue = json!({ "upcoming": [{ "uid": "1", "source": "context", "item": entity(A, "a", "X") }] });
        let tracks = station_tracks(&now, &queue, SEED);
        assert_eq!(tracks.len(), 1);
        assert!(tracks[0].url.ends_with(A));
    }
}
