//! The player's playlists (`musicdb`'s `playlist`, `playlist_item`): named,
//! ordered lists of tracks. Playing one is the frontend's business — it
//! sends the items as an ordinary `set_queue` command — so nothing here
//! touches the playback session.
//!
//! - `GET /api/playlists`: `{"playlists": [{id, name, item_count, ...}]}`,
//!   most recently changed first.
//! - `POST /api/playlists` `{"name"}` creates one: the new playlist.
//! - `GET /api/playlists/{id}`: the playlist with its `items`, each with the
//!   entry it resolves to now (`null` once its anchor is gone), title,
//!   artists, and whether it's playable.
//! - `PATCH /api/playlists/{id}` `{"name"}` renames; `DELETE` deletes.
//! - `POST /api/playlists/{id}/items` `{"entry_ids", "allow_duplicates"?}`
//!   appends: `{"added": [item_id], "duplicates": [entry_id],
//!   "missing": [entry_id]}`. Entries already in the playlist are skipped
//!   unless `allow_duplicates`; `missing` are unknown or sourceless
//!   entries, and anything that isn't a track.
//! - `DELETE /api/playlists/{id}/items/{item_id}` removes one item.
//! - `PUT /api/playlists/{id}/order` `{"item_ids"}` reorders: every item,
//!   once, in the new order.

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    time::{SystemTime, UNIX_EPOCH},
};

use crate::musicdb::{Error as DbError, PlaylistRow};
use bytes::Bytes;
use hyper::{Method, StatusCode};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::player::{
    Core,
    entries::entry_summaries,
    library::embed_for,
    ops::{NewItem, Op, OpError, Outcome, current_id},
    respond::{self, HyperResponse, op_error, op_unexpected},
};

const PREFIX: &str = "/api/playlists";

pub fn handles(path: &str) -> bool {
    path == PREFIX || path.starts_with("/api/playlists/")
}

pub async fn route(state: &Core, method: &Method, path: &str, body: Bytes) -> HyperResponse {
    let rest = &path[PREFIX.len()..];
    let segments: Vec<&str> = rest.split('/').skip(1).collect();
    match (method, segments.as_slice()) {
        (&Method::GET, []) => list(state).await,
        (&Method::POST, []) => create(state, &body).await,
        (_, []) => respond::method_not_allowed(),
        (_, [""]) => respond::not_found(),
        (_, [id, tail @ ..]) => {
            let Ok(id) = id.parse::<i64>() else {
                return bad_request("playlist id must be numeric");
            };
            let id = current_id(state, "playlist", id).await;
            match (method, tail) {
                (&Method::GET, []) => show(state, id).await,
                (&Method::PATCH, []) => rename(state, id, &body).await,
                (&Method::DELETE, []) => delete(state, id).await,
                (&Method::POST, ["items"]) => add_items(state, id, &body).await,
                (&Method::DELETE, ["items", item_id]) => match item_id.parse::<i64>() {
                    Ok(item_id) => remove_item(state, id, item_id).await,
                    Err(_) => bad_request("item id must be numeric"),
                },
                (&Method::PUT, ["order"]) => reorder(state, id, &body).await,
                (_, [] | ["items"] | ["items", _] | ["order"]) => respond::method_not_allowed(),
                _ => respond::not_found(),
            }
        }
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

fn internal(message: &str) -> HyperResponse {
    respond::error(StatusCode::INTERNAL_SERVER_ERROR, "internal", message)
}

fn db_error(e: DbError) -> HyperResponse {
    match e {
        DbError::InvalidInput(msg) | DbError::Blocked(msg) => bad_request(&msg),
        DbError::Database(_) => internal(&e.to_string()),
    }
}

fn ok_or_not_found(result: Result<Outcome, OpError>) -> HyperResponse {
    match result {
        Ok(Outcome::Done) => respond::json(StatusCode::OK, json!({ "ok": true })),
        Ok(Outcome::NotFound) => respond::not_found(),
        Ok(other) => op_unexpected(&other),
        Err(e) => op_error(e),
    }
}

fn playlist_json(p: &PlaylistRow) -> Value {
    json!({
        "id": p.id,
        "name": p.name,
        "item_count": p.item_count,
        "created_at": p.created_at,
        "updated_at": p.updated_at,
    })
}

/// The playlist as it is now, or the response to send instead.
async fn current(state: &Core, id: i64) -> Result<PlaylistRow, HyperResponse> {
    match state.db.playlist(id).await {
        Ok(Some(p)) => Ok(p),
        Ok(None) => Err(respond::not_found()),
        Err(e) => Err(db_error(e)),
    }
}

async fn list(state: &Core) -> HyperResponse {
    match state.db.playlists().await {
        Ok(rows) => respond::json(
            StatusCode::OK,
            json!({ "playlists": rows.iter().map(playlist_json).collect::<Vec<_>>() }),
        ),
        Err(e) => db_error(e),
    }
}

#[derive(Deserialize)]
struct NameBody {
    name: String,
}

async fn create(state: &Core, body: &[u8]) -> HyperResponse {
    let Ok(NameBody { name }) = serde_json::from_slice(body) else {
        return bad_request("expected {\"name\": <string>}");
    };
    let op = Op::PlaylistCreate {
        playlist_id: None,
        name,
        at: now(),
    };
    let id = match state.submit(op).await {
        Ok(Outcome::Created(id)) => id,
        Ok(other) => return op_unexpected(&other),
        Err(e) => return op_error(e),
    };
    match current(state, id).await {
        Ok(p) => respond::json(StatusCode::CREATED, playlist_json(&p)),
        Err(response) => response,
    }
}

async fn rename(state: &Core, id: i64, body: &[u8]) -> HyperResponse {
    let Ok(NameBody { name }) = serde_json::from_slice(body) else {
        return bad_request("expected {\"name\": <string>}");
    };
    let op = Op::PlaylistRename {
        playlist_id: id,
        name,
        at: now(),
    };
    match state.submit(op).await {
        Ok(Outcome::Done) => match current(state, id).await {
            Ok(p) => respond::json(StatusCode::OK, playlist_json(&p)),
            Err(response) => response,
        },
        Ok(Outcome::NotFound) => respond::not_found(),
        Ok(other) => op_unexpected(&other),
        Err(e) => op_error(e),
    }
}

async fn delete(state: &Core, id: i64) -> HyperResponse {
    ok_or_not_found(state.submit(Op::PlaylistDelete { playlist_id: id }).await)
}

async fn show(state: &Core, id: i64) -> HyperResponse {
    let playlist = match current(state, id).await {
        Ok(p) => p,
        Err(response) => return response,
    };
    let items = match state.db.playlist_items(id).await {
        Ok(items) => items,
        Err(e) => return db_error(e),
    };
    let entry_ids: Vec<i64> = items
        .iter()
        .filter_map(|i| i.entry_id)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let summaries = match entry_summaries(&state.db, &entry_ids).await {
        Ok(s) => s,
        Err(e) => return internal(&e.to_string()),
    };
    // Credits are per soft-identity, like the graph's: one line per entry.
    // Missing lines just leave the items unlabelled.
    let artists: HashMap<i64, Vec<String>> =
        match crate::player::playback::artist_lines(&state.db, &entry_ids).await {
            Ok(lines) => lines
                .into_iter()
                .map(|(id, line)| (id, line.into_iter().map(|a| a.name).collect()))
                .collect(),
            Err(e) => {
                tracing::warn!("couldn't read playlist artist lines: {e:#}");
                HashMap::new()
            }
        };
    // Rows of name-only songs offer "Get full info"; without the answer
    // they just don't.
    let stubs = crate::pipeline::promote::name_only(&state.db, &entry_ids)
        .await
        .unwrap_or_else(|e| {
            tracing::warn!("couldn't tell which items are name-only: {e:#}");
            Default::default()
        });
    let items: Vec<Value> = items
        .iter()
        .map(|item| {
            let summary = item.entry_id.and_then(|id| summaries.get(&id));
            let playable = summary.is_some_and(|s| {
                s.sources
                    .iter()
                    .any(|src| embed_for(&src.source, &src.identifier).is_some())
            });
            json!({
                "item_id": item.id,
                "entry_id": item.entry_id,
                "title": summary.and_then(|s| s.title.clone()).or_else(|| item.title.clone()),
                "artists": item.entry_id.and_then(|id| artists.get(&id)).cloned().unwrap_or_default(),
                "playable": playable,
                "stub": item.entry_id.is_some_and(|id| stubs.contains(&id)),
                "added_at": item.added_at,
            })
        })
        .collect();
    let mut body = playlist_json(&playlist);
    body["items"] = Value::Array(items);
    respond::json(StatusCode::OK, body)
}

#[derive(Deserialize)]
struct AddBody {
    entry_ids: Vec<i64>,
    #[serde(default)]
    allow_duplicates: bool,
}

async fn add_items(state: &Core, id: i64, body: &[u8]) -> HyperResponse {
    let Ok(AddBody {
        entry_ids,
        allow_duplicates,
    }) = serde_json::from_slice(body)
    else {
        return bad_request("expected {\"entry_ids\": [<number>, ...]}");
    };
    if let Err(response) = current(state, id).await {
        return response;
    }
    let existing = match state.db.playlist_items(id).await {
        Ok(items) => items,
        Err(e) => return db_error(e),
    };
    let existing_ids: Vec<i64> = existing.iter().filter_map(|i| i.entry_id).collect();
    let mut wanted: Vec<i64> = entry_ids.clone();
    wanted.extend(&existing_ids);
    wanted.sort_unstable();
    wanted.dedup();
    let summaries = match entry_summaries(&state.db, &wanted).await {
        Ok(s) => s,
        Err(e) => return internal(&e.to_string()),
    };
    // What's in the playlist already, soft-linked copies included: the
    // same track under another entry is still the same track.
    let mut present: HashSet<i64> = HashSet::new();
    for id in existing_ids {
        present.insert(id);
        if let Some(s) = summaries.get(&id) {
            present.extend(&s.soft_linked_ids);
        }
    }

    let mut new_items = Vec::new();
    let (mut duplicates, mut missing) = (Vec::new(), Vec::new());
    for entry_id in entry_ids {
        if summaries
            .get(&entry_id)
            .is_none_or(|s| s.entry_type != "track")
        {
            missing.push(entry_id);
            continue;
        }
        if !allow_duplicates && present.contains(&entry_id) {
            duplicates.push(entry_id);
            continue;
        }
        let anchor = match state.db.playlist_anchor(entry_id).await {
            Ok(anchor) => anchor,
            Err(e) => return db_error(e),
        };
        let Some((source, identifier)) = anchor else {
            missing.push(entry_id);
            continue;
        };
        if !allow_duplicates {
            present.insert(entry_id);
            if let Some(s) = summaries.get(&entry_id) {
                present.extend(&s.soft_linked_ids);
            }
        }
        new_items.push(NewItem {
            item_id: None,
            source,
            identifier,
            title: summaries.get(&entry_id).and_then(|s| s.title.clone()),
        });
    }
    let added = if new_items.is_empty() {
        Vec::new()
    } else {
        let op = Op::PlaylistAdd {
            playlist_id: id,
            items: new_items,
            at: now(),
        };
        match state.submit(op).await {
            Ok(Outcome::Items(ids)) => ids,
            Ok(Outcome::NotFound) => return respond::not_found(),
            Ok(other) => return op_unexpected(&other),
            Err(e) => return op_error(e),
        }
    };
    respond::json(
        StatusCode::OK,
        json!({ "added": added, "duplicates": duplicates, "missing": missing }),
    )
}

async fn remove_item(state: &Core, id: i64, item_id: i64) -> HyperResponse {
    let op = Op::PlaylistRemove {
        playlist_id: id,
        item_id,
        at: now(),
    };
    ok_or_not_found(state.submit(op).await)
}

#[derive(Deserialize)]
struct OrderBody {
    item_ids: Vec<i64>,
}

async fn reorder(state: &Core, id: i64, body: &[u8]) -> HyperResponse {
    let Ok(OrderBody { item_ids }) = serde_json::from_slice(body) else {
        return bad_request("expected {\"item_ids\": [<number>, ...]}");
    };
    let op = Op::PlaylistReorder {
        playlist_id: id,
        item_ids,
        at: now(),
    };
    ok_or_not_found(state.submit(op).await)
}
