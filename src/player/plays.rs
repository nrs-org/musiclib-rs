//! The player's listening history (`musicdb`'s `play_event`), reported by
//! the frontend as tracks play:
//!
//! - `POST /api/plays` `{"entry_id"}` starts a play: `{"play_id", "started_at"}`.
//! - `POST /api/plays/{id}` `{"listened_seconds"}` reports how much of it has
//!   been heard so far (POST rather than PATCH so `navigator.sendBeacon` can
//!   send the last report as the page closes).
//! - `GET /api/plays/last?since=` is each entry's latest counted play (skips
//!   under `MIN_COUNTED_PLAY_SECONDS` aren't plays), for the shuffle
//!   cooldown: `{"plays": [[entry_id, started_at], ...]}`, unix seconds.
//!
//! Nothing here knows about NRS; the `nrs` extension reads the log on its
//! own schedule (`nrs_bridge::export_listening_loop`).

use std::time::{SystemTime, UNIX_EPOCH};

use crate::musicdb::Error as DbError;
use bytes::Bytes;
use hyper::{Method, StatusCode};
use serde::Deserialize;
use serde_json::json;

use crate::player::{
    Core,
    ops::{EntryRef, Op, Outcome},
    respond::{self, HyperResponse, op_error, op_unexpected, parse_query},
};

const PREFIX: &str = "/api/plays";

pub fn handles(path: &str) -> bool {
    path == PREFIX || path.starts_with("/api/plays/")
}

pub async fn route(
    state: &Core,
    method: &Method,
    path: &str,
    query: &str,
    body: Bytes,
) -> HyperResponse {
    match (method, &path[PREFIX.len()..]) {
        (&Method::POST, "") => start(state, &body).await,
        (&Method::GET, "/last") => last(state, query).await,
        (&Method::POST, rest) if rest.starts_with('/') => progress(state, &rest[1..], &body).await,
        (_, "" | "/last") => respond::method_not_allowed(),
        _ => respond::not_found(),
    }
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

fn bad_request(message: &str) -> HyperResponse {
    respond::error(StatusCode::BAD_REQUEST, "invalid_input", message)
}

fn db_error(e: DbError) -> HyperResponse {
    match e {
        DbError::InvalidInput(msg) | DbError::Blocked(msg) => bad_request(&msg),
        DbError::Database(_) => respond::error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            &e.to_string(),
        ),
    }
}

#[derive(Deserialize)]
struct StartBody {
    entry_id: i64,
    #[serde(default)]
    session_key: Option<String>,
}

async fn start(state: &Core, body: &[u8]) -> HyperResponse {
    let Ok(StartBody {
        entry_id,
        session_key,
    }) = serde_json::from_slice(body)
    else {
        return bad_request("expected {\"entry_id\": <number>}");
    };
    let pair = match state.db.playlist_anchor(entry_id).await {
        Ok(pair) => pair,
        Err(e) => return db_error(e),
    };
    let op = Op::PlayStart {
        play_id: None,
        entry: EntryRef { id: entry_id, pair },
        started_at: now(),
        session_key,
    };
    match state.submit(op).await {
        Ok(Outcome::Play { row, .. }) => respond::json(
            StatusCode::OK,
            json!({
                "play_id": row.id, "started_at": row.started_at, "listened_seconds": row.listened_seconds,
            }),
        ),
        Ok(Outcome::NotFound) => respond::not_found(),
        Ok(other) => op_unexpected(&other),
        Err(e) => op_error(e),
    }
}

#[derive(Deserialize)]
struct ProgressBody {
    listened_seconds: f64,
    #[serde(default)]
    reporter: Option<String>,
}

async fn progress(state: &Core, id: &str, body: &[u8]) -> HyperResponse {
    let Ok(play_id) = id.parse::<i64>() else {
        return bad_request("play id must be numeric");
    };
    let Ok(ProgressBody {
        listened_seconds,
        reporter,
    }) = serde_json::from_slice(body)
    else {
        return bad_request("expected {\"listened_seconds\": <number>}");
    };
    let op = Op::PlayProgress {
        play_id,
        listened_seconds,
        reporter,
    };
    match state.submit(op).await {
        Ok(Outcome::Done) => respond::json(StatusCode::OK, json!({ "ok": true })),
        Ok(Outcome::NotFound) => respond::not_found(),
        Ok(other) => op_unexpected(&other),
        Err(e) => op_error(e),
    }
}

async fn last(state: &Core, query: &str) -> HyperResponse {
    let since = parse_query(query)
        .get("since")
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(0);
    match state.db.last_counted_plays(since).await {
        Ok(plays) => respond::json(StatusCode::OK, json!({ "plays": plays })),
        Err(e) => db_error(e),
    }
}
