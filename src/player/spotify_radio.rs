//! Spotify radio's source: a station read from a Spotify Soloist daemon
//! (<https://developer.spotify.com/documentation/soloist>), shared by the PC
//! server and the edge. See `bin/server/spotify_radio.rs` for the route and
//! docs/radio.md for the setup.
//!
//! Spotify's Web API recommendations endpoint is closed to new apps, but a
//! Connect device can play a track's station (`spotify:station:track:<id>`)
//! and Soloist shows its queue: about 50 tracks. A harvest plays the
//! station, pauses at once (nothing is heard) and reads the queue, all over
//! one connection to the daemon's WebSocket API (the protocol `soloist ctl`
//! speaks, one connection per command): the daemon may be across the
//! tailnet, where every new connection costs about a second. Harvests run
//! one at a time and are cached per seed for `CACHE_TTL`.
//!
//! Configuration: `SOLOIST_WS` (`ADDR:PORT`); unset, the daemon's address
//! is read from its data directory (`SOLOIST_DATA_DIR`, default
//! `~/.local/share/soloist`: `ws.addr` and `ws.port`), as `soloist ctl` does.

use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, LazyLock, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context as _, anyhow, bail};
use hyper::StatusCode;
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;
use tracing::{info, warn};

use super::{
    radio::{RadioRequest, RadioTrack, find_seed, in_library, pick_entries},
    respond::{self, HyperResponse},
};
use crate::musicdb::MusicDb;
use crate::providers::backends::spotify::{self, canonicalize::match_track_url};

pub const SOURCE: &str = spotify::SOURCE;
const CACHE_TTL: Duration = Duration::from_secs(6 * 3600);
/// How long a harvest waits for the station's queue to load.
const LOAD_TIMEOUT: Duration = Duration::from_secs(10);
const POLL_INTERVAL: Duration = Duration::from_millis(300);
/// How long connecting, or one answer from the daemon, may take.
const WS_TIMEOUT: Duration = Duration::from_secs(8);
const QUEUE_LIMIT: u32 = 100;

/// The seed's track id, when `identifier` is a Spotify track.
pub fn seed_id(identifier: &str) -> Option<String> {
    match_track_url(identifier).map(str::to_string)
}

/// Whether a Soloist daemon is configured here (`SOLOIST_WS`).
pub fn configured() -> bool {
    std::env::var_os("SOLOIST_WS").is_some()
}

/// The path both servers answer on.
pub const PATH: &str = "/api/radio/spotify";

/// `POST /api/radio/spotify` for the edge: the station is matched to the
/// library only. The edge database is a snapshot the PC replaces, so a
/// track the library lacks is never saved or imported here (`import` is
/// ignored); the answer has the PC server's shape.
pub async fn route_matching_only(
    db: &MusicDb,
    method: &hyper::Method,
    body: &[u8],
) -> HyperResponse {
    if *method != hyper::Method::POST {
        return respond::method_not_allowed();
    }
    let req: RadioRequest = match serde_json::from_slice(body) {
        Ok(r) => r,
        Err(e) => {
            return respond::error(StatusCode::BAD_REQUEST, "invalid_input", &e.to_string());
        }
    };
    match answer_matching_only(db, &req).await {
        Ok(v) => respond::json(StatusCode::OK, v),
        Err(e) => {
            warn!("spotify radio: {e:#}");
            respond::error(StatusCode::BAD_GATEWAY, "radio_failed", &format!("{e:#}"))
        }
    }
}

async fn answer_matching_only(db: &MusicDb, req: &RadioRequest) -> anyhow::Result<Value> {
    let Some((seed_entry, seed_url, seed_id)) = find_seed(db, &req.seeds, SOURCE, seed_id).await?
    else {
        return Ok(json!({
            "seed": null, "entries": [], "tracks": [], "harvested": false, "importing": 0,
        }));
    };
    let (tracks, harvested) = station(&seed_id).await?;
    let found = in_library(db, SOURCE, &tracks).await?;
    let entries = pick_entries(db, &tracks, &found, Some(seed_entry), req).await?;
    let listed: Vec<Value> = tracks
        .iter()
        .map(|t| json!({ "entry_id": found.get(&t.url), "stub": false, "track": t }))
        .collect();
    Ok(json!({
        "seed": { "entry_id": seed_entry, "url": seed_url },
        "harvested": harvested,
        "entries": entries,
        "tracks": listed,
        "importing": 0,
    }))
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

/// True while a station harvest temporarily borrows Soloist playback.
static HARVESTING: AtomicBool = AtomicBool::new(false);

struct HarvestFlag;

impl HarvestFlag {
    fn enter() -> Self {
        HARVESTING.store(true, Ordering::Release);
        Self
    }
}

impl Drop for HarvestFlag {
    fn drop(&mut self) {
        HARVESTING.store(false, Ordering::Release);
    }
}

/// Whether a Spotify radio harvest is currently borrowing Soloist.
pub fn is_harvesting() -> bool {
    HARVESTING.load(Ordering::Acquire)
}

/// Wait until any in-flight radio harvest finishes before taking over Soloist.
pub async fn wait_for_harvest() {
    let _guard = RADIO.harvest.lock().await;
}

/// The station of track `seed_id`, from the cache or a fresh harvest
/// (`true`).
pub async fn station(seed_id: &str) -> anyhow::Result<(Arc<Vec<RadioTrack>>, bool)> {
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
/// the queue has loaded: the same tracks on two polls in a row. One
/// connection for the whole harvest.
async fn harvest(seed_id: &str) -> anyhow::Result<Vec<RadioTrack>> {
    let _flag = HarvestFlag::enter();
    let uri = format!("spotify:station:track:{seed_id}");
    let mut ws = Soloist::connect().await?;
    ws.send(json!({ "command": "play", "uri": uri })).await?;
    ws.send(json!({ "command": "pause" })).await?;

    let deadline = Instant::now() + LOAD_TIMEOUT;
    let mut last: Vec<RadioTrack> = Vec::new();
    loop {
        let (now, queue) = ws.snapshot().await?;
        if now.pointer("/context/uri").and_then(Value::as_str) == Some(uri.as_str()) {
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

/// Soloist's data directory, where it writes its WebSocket address.
fn data_dir() -> std::path::PathBuf {
    if let Some(dir) = std::env::var_os("SOLOIST_DATA_DIR") {
        return dir.into();
    }
    directories::BaseDirs::new()
        .map(|d| d.data_dir().join("soloist"))
        .unwrap_or_else(|| "soloist".into())
}

/// The daemon's `ADDR:PORT`: `SOLOIST_WS`, else its data directory's
/// `ws.addr` and `ws.port`.
fn ws_addr() -> anyhow::Result<String> {
    if let Ok(ws) = std::env::var("SOLOIST_WS") {
        return Ok(ws);
    }
    let dir = data_dir();
    let read = |name: &str| {
        std::fs::read_to_string(dir.join(name))
            .map(|s| s.trim().to_string())
            .with_context(|| {
                format!(
                    "no Soloist address: set SOLOIST_WS or run the daemon with --ws ({} has no {name})",
                    dir.display()
                )
            })
    };
    Ok(format!("{}:{}", read("ws.addr")?, read("ws.port")?))
}

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// A connection to Soloist's WebSocket API: JSON commands
/// (`{"type": "command", "command": ...}`) in; events out, which also
/// answer the `get_*` commands (`playback_state`, `queue_changed`), and
/// `{"type": "error", "message"}` for a command it refused.
pub struct Soloist {
    socket: Socket,
    addr: String,
}

impl Soloist {
    pub async fn connect() -> anyhow::Result<Self> {
        let addr = ws_addr()?;
        Self::connect_addr(addr).await
    }

    pub async fn connect_addr(addr: String) -> anyhow::Result<Self> {
        let (socket, _) = tokio::time::timeout(
            WS_TIMEOUT,
            tokio_tungstenite::connect_async(format!("ws://{addr}")),
        )
        .await
        .map_err(|_| anyhow!("Soloist at {addr}: connecting timed out"))?
        .with_context(|| format!("cannot reach Soloist at {addr}: is it running with --ws?"))?;
        Ok(Self { socket, addr })
    }

    pub async fn send(&mut self, mut command: Value) -> anyhow::Result<()> {
        use futures::SinkExt as _;
        command["type"] = json!("command");
        self.socket
            .send(Message::text(command.to_string()))
            .await
            .with_context(|| format!("Soloist at {}: sending {command}", self.addr))
    }

    /// The next event, failing on an `error` one. (Fragmented messages
    /// arrive whole: tungstenite reassembles them.)
    pub async fn event(&mut self) -> anyhow::Result<Value> {
        self.event_timeout(WS_TIMEOUT)
            .await?
            .ok_or_else(|| anyhow!("Soloist at {}: no answer in {WS_TIMEOUT:?}", self.addr))
    }

    /// The next event with a custom timeout (`Ok(None)` on timeout).
    pub async fn event_timeout(&mut self, limit: Duration) -> anyhow::Result<Option<Value>> {
        use futures::StreamExt as _;
        let deadline = tokio::time::Instant::now() + limit;
        loop {
            let Ok(next) = tokio::time::timeout_at(deadline, self.socket.next()).await else {
                return Ok(None);
            };
            let msg = next
                .ok_or_else(|| anyhow!("Soloist at {}: connection closed", self.addr))?
                .with_context(|| format!("Soloist at {}", self.addr))?;
            let Message::Text(text) = msg else {
                continue; // pings (tungstenite answers them) and the like
            };
            let event: Value = serde_json::from_str(&text)
                .with_context(|| format!("Soloist at {}: bad JSON", self.addr))?;
            if event.get("type").and_then(Value::as_str) == Some("error") {
                let message = event.get("message").and_then(Value::as_str).unwrap_or("?");
                bail!(
                    "Soloist at {}: {message} (is it paired and logged in?)",
                    self.addr
                );
            }
            return Ok(Some(event));
        }
    }

    /// The playback state and the queue, as `ctl now` and `ctl queue`
    /// show them: asks for both, then reads events (the latest state wins)
    /// until the queue's answer, which comes last.
    pub async fn snapshot(&mut self) -> anyhow::Result<(Value, Value)> {
        self.send(json!({ "command": "get_state" })).await?;
        self.send(json!({ "command": "get_queue", "limit": QUEUE_LIMIT }))
            .await?;
        let mut state = None;
        loop {
            let Some(event) = self.event_timeout(WS_TIMEOUT).await? else {
                bail!("Soloist at {}: no answer in {WS_TIMEOUT:?}", self.addr);
            };
            match event.get("type").and_then(Value::as_str) {
                Some("playback_state") => state = Some(event),
                Some("queue_changed") => {
                    if let Some(state) = state {
                        return Ok((state, event));
                    }
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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
