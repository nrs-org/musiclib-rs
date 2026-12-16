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

use std::sync::Arc;

use bytes::Bytes;
use hyper::Method;
use musiclib_rs::{
    player::youtube_radio::{Flavor, no_seed, start},
    providers::backends::youtube_api,
};
use serde_json::Value;

use crate::{
    radio::{self, RadioRequest},
    respond::HyperResponse,
    state::AppState,
};

pub use musiclib_rs::player::youtube_radio::{clear_cache, handles, helper_url, http};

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

async fn recommend(
    state: &Arc<AppState>,
    flavor: Flavor,
    req: RadioRequest,
) -> anyhow::Result<Value> {
    let Some(started) = start(&state.db, flavor, &req).await? else {
        return Ok(no_seed());
    };
    let tracks = started.tracks(&req);
    radio::answer(
        state,
        &radio::Source {
            provider: youtube_api::SOURCE,
            label: flavor.label(),
        },
        &tracks,
        started.entry,
        &started.url,
        &req,
        started.fields(),
    )
    .await
}
