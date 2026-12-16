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

use std::sync::Arc;

use bytes::Bytes;
use hyper::Method;
use musiclib_rs::player::spotify_radio;
use serde_json::{Value, json};

use crate::{
    radio::{self, RadioRequest},
    respond::HyperResponse,
    state::AppState,
};

const PATH: &str = spotify_radio::PATH;

pub fn handles(path: &str) -> bool {
    path == PATH
}

pub async fn route(state: &Arc<AppState>, method: &Method, body: Bytes) -> HyperResponse {
    radio::route("spotify", method, &body, |req| recommend(state, req)).await
}

async fn recommend(state: &Arc<AppState>, req: RadioRequest) -> anyhow::Result<Value> {
    let seed = radio::find_seed(
        state,
        &req.seeds,
        spotify_radio::SOURCE,
        spotify_radio::seed_id,
    )
    .await?;
    let Some((seed_entry, seed_url, seed_id)) = seed else {
        return Ok(json!({
            "seed": null, "entries": [], "tracks": [], "harvested": false, "importing": 0,
        }));
    };
    let (tracks, harvested) = spotify_radio::station(&seed_id).await?;
    radio::answer(
        state,
        &radio::Source {
            provider: spotify_radio::SOURCE,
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
