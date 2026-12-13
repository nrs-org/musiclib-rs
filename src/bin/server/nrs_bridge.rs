//! The player's NRS extension, behind the `nrs` feature: what the
//! now-playing drawer shows and writes, and listening time exported from
//! the play log. NRS is a client of musiclib, never a dependency of it:
//! everything here goes through the NRS app's own HTTP API
//! (`/api/v1/...`), nothing else in the server calls into this module, and
//! an unreachable NRS app only ever makes these endpoints answer
//! `503 nrs_unavailable` (the drawer then hides its NRS parts).
//!
//! - `GET /api/nrs/status`: whether the NRS app answers.
//! - `GET /api/nrs/anchors`: latest frozen score-anchor ladder per lane from
//!   `--nrs-anchors-db` / `$NRS_ANCHORS_DB` (read-only SQLite).
//! - `GET /api/nrs/neighbors/{entry_id}`: NRS music-graded tracks annotated
//!   with affinity to `entry_id` (same artist, album, credits, playlist,
//!   collaborators, NRS relations) for calibrating the quick-rate slider.
//! - `GET /api/nrs/now/{entry_id}[?release=]`: for the playing edition,
//!   the edition NRS ranks (`EditionProjection::rank_target`), its NRS
//!   entry, score, impacts and profile, its albums (and `release`, the one
//!   it's playing from), and its listening time. The library half is
//!   answered even when NRS isn't.
//! - `GET /api/nrs/duplicates/{entry_id}`: the NRS entries bound to the
//!   edition `entry_id` ranks as, when there are several (see `merge`), for
//!   the entry page's warning. Empty with one or none.
//! - `POST /api/nrs/score`: binds a library entry to NRS if needed, then
//!   upserts profile impacts, removes a visual grade, or adds a response.
//! - `POST /api/nrs/export`: runs a listening-time export now.
//! - `POST /api/nrs/merge`: merges one NRS entry into another (NRS's own
//!   `entries/{id}/merge`, a plain union), then removes what the union
//!   repeats by this bridge's conventions (`merge_cleanup`). Without
//!   `apply`, previews both. The drawer offers it when one identity is
//!   bound to several NRS entries (`nrs.duplicates`): an entry adopted
//!   before its identity was linked to another bound one.
//! - `/api/nrs/v1/...`: passed through to the NRS app's `/api/v1/...`, for
//!   the drawer's direct reads and writes (relation suggestions, palette,
//!   media, visual grades).
//!
//! Listening time: `export_listening_loop` periodically adds the play
//! log's unexported time (`MusicDb::plays_pending_export`) to each ranked
//! edition's `music_consumed_progress` impact, as minutes. Only entries
//! already bound in NRS are exported to; the rest stay pending until
//! they're bound (the drawer's first score binds), so listening alone
//! never adds entries to NRS.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context as _, anyhow};
use bytes::Bytes;
use hyper::{Method, StatusCode};
use musiclib_rs::musicdb::{EditionProjection, SoftIdentityProjection};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tracing::{debug, info, warn};

use crate::{
    entries::entry_summaries_with,
    nrs_pool::{self, NrsPool},
    respond::{self, HyperResponse, parse_query},
    state::AppState,
};

/// `play_export.target` for this exporter.
const EXPORT_TARGET: &str = "nrs";
/// The impact kind listening time accrues on (a track's consumed slot).
const CONSUMED_KIND: &str = "music_consumed_progress";
const EXPORT_EVERY: Duration = Duration::from_secs(120);
const FIRST_EXPORT_AFTER: Duration = Duration::from_secs(20);

pub struct BridgeState {
    client: reqwest::Client,
    /// Library entry -> NRS entry, for bindings made here since the pool
    /// was last built (the pool picks them up on its next build).
    adopted: Mutex<HashMap<i64, String>>,
    /// Held while an export runs, so a manual export and the loop's
    /// never add the same time twice.
    exporting: tokio::sync::Mutex<()>,
}

impl Default for BridgeState {
    fn default() -> Self {
        Self {
            client: reqwest::Client::builder()
                .timeout(Duration::from_secs(15))
                .build()
                .expect("reqwest client"),
            adopted: Mutex::default(),
            exporting: tokio::sync::Mutex::default(),
        }
    }
}

pub fn handles(path: &str) -> bool {
    path.starts_with("/api/nrs/")
}

pub async fn route(
    state: &Arc<AppState>,
    method: &Method,
    path: &str,
    query: &str,
    body: Bytes,
) -> HyperResponse {
    let rest = &path["/api/nrs".len()..];
    let result = match (method, rest) {
        (&Method::GET, "/status") => Ok(status(state).await),
        (&Method::GET, "/anchors") => Ok(anchors(state).await),
        (&Method::GET, p) if p.starts_with("/neighbors/") => {
            match p["/neighbors/".len()..].parse::<i64>() {
                Ok(id) => neighbors(state, id).await,
                Err(_) => Err(BridgeError::BadRequest("entry id must be numeric".into())),
            }
        }
        (&Method::GET, p) if p.starts_with("/now/") => match p["/now/".len()..].parse::<i64>() {
            Ok(id) => {
                let release = parse_query(query)
                    .get("release")
                    .and_then(|r| r.parse::<i64>().ok());
                now_playing(state, id, release).await
            }
            Err(_) => Err(BridgeError::BadRequest("entry id must be numeric".into())),
        },
        (&Method::GET, p) if p.starts_with("/duplicates/") => {
            match p["/duplicates/".len()..].parse::<i64>() {
                Ok(id) => duplicates(state, id).await,
                Err(_) => Err(BridgeError::BadRequest("entry id must be numeric".into())),
            }
        }
        (&Method::POST, "/score") => score(state, &body).await,
        (&Method::POST, "/merge") => merge(state, &body).await,
        (&Method::POST, "/export") => export_listening(state)
            .await
            .map(|n| json!({ "exported_to": n }))
            .map_err(BridgeError::Nrs),
        (m, p) if p.starts_with("/v1/") => {
            return proxy(state, m, &p["/v1/".len()..], query, body).await;
        }
        _ => return respond::not_found(),
    };
    match result {
        Ok(body) => respond::json(StatusCode::OK, body),
        Err(e) => e.response(),
    }
}

enum BridgeError {
    BadRequest(String),
    NotFound,
    /// The NRS app is unreachable or answered with an error.
    Nrs(anyhow::Error),
    Internal(anyhow::Error),
}

impl BridgeError {
    fn response(self) -> HyperResponse {
        match self {
            Self::BadRequest(m) => respond::error(StatusCode::BAD_REQUEST, "invalid_input", &m),
            Self::NotFound => respond::not_found(),
            Self::Nrs(e) => respond::error(
                StatusCode::SERVICE_UNAVAILABLE,
                "nrs_unavailable",
                &format!("{e:#}"),
            ),
            Self::Internal(e) => respond::error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                &format!("{e:#}"),
            ),
        }
    }
}

impl<E: Into<anyhow::Error>> From<E> for BridgeError {
    fn from(e: E) -> Self {
        Self::Internal(e.into())
    }
}

// ---- NRS app client ----

fn nrs_url(state: &AppState, path: &str) -> String {
    format!("{}/api/v1/{path}", state.nrs_url.trim_end_matches('/'))
}

/// One NRS API call: the JSON body, or an error naming NRS's own message.
async fn nrs_call(
    state: &AppState,
    method: reqwest::Method,
    path: &str,
    body: Option<&Value>,
) -> anyhow::Result<Value> {
    let mut request = state
        .nrs_bridge
        .client
        .request(method.clone(), nrs_url(state, path));
    if let Some(body) = body {
        request = request.json(body);
    }
    let response = request
        .send()
        .await
        .with_context(|| format!("reaching NRS at {}", state.nrs_url))?;
    let status = response.status();
    let value: Value = response.json().await.unwrap_or(Value::Null);
    if !status.is_success() {
        let message = value["error"].as_str().unwrap_or("no message");
        return Err(anyhow!("NRS {method} {path}: {status}: {message}"));
    }
    Ok(value)
}

async fn nrs_get(state: &AppState, path: &str) -> anyhow::Result<Value> {
    nrs_call(state, reqwest::Method::GET, path, None).await
}

fn entry_path(nrs_id: &str, rest: &str) -> String {
    format!("entries/{}{rest}", urlencoding::encode(nrs_id))
}

/// A browser link to the entry's NRS page, through `nrs_public_url`.
fn entry_link(state: &AppState, nrs_id: &str) -> String {
    format!(
        "{}/entries/{}",
        state.nrs_public_url.trim_end_matches('/'),
        urlencoding::encode(nrs_id)
    )
}

async fn status(state: &Arc<AppState>) -> Value {
    let ping = state
        .nrs_bridge
        .client
        .get(nrs_url(state, "entries?limit=1"))
        .timeout(Duration::from_secs(3))
        .send()
        .await
        .and_then(|r| r.error_for_status());
    match ping {
        Ok(_) => json!({ "available": true, "nrs_url": state.nrs_url }),
        Err(e) => json!({ "available": false, "nrs_url": state.nrs_url, "error": e.to_string() }),
    }
}

#[derive(Deserialize)]
struct AnchorSlot {
    impact: Option<String>,
    value: f64,
    #[serde(default)]
    note: String,
    #[serde(default)]
    confirmed: bool,
}

async fn anchors(state: &Arc<AppState>) -> Value {
    let Some(path) = state.nrs_anchors_db.clone() else {
        return json!({ "available": false, "lanes": {} });
    };
    if !path.is_file() {
        return json!({ "available": false, "lanes": {} });
    }
    match tokio::task::spawn_blocking(move || load_anchors_from_db(&path)).await {
        Ok(Ok(lanes)) => json!({ "available": true, "lanes": lanes }),
        Ok(Err(e)) => {
            warn!("reading NRS anchors DB failed: {e:#}");
            json!({ "available": false, "error": format!("{e:#}"), "lanes": {} })
        }
        Err(e) => {
            warn!("NRS anchors DB task panicked: {e}");
            json!({ "available": false, "error": e.to_string(), "lanes": {} })
        }
    }
}

/// Reads the latest frozen `anchor_version` per lane from the rebalance tool's
/// `state.sqlite`, resolving each impact ID against its `item` table for the
/// NRS entry ID and title.
fn load_anchors_from_db(path: &std::path::Path) -> anyhow::Result<BTreeMap<String, Value>> {
    use rusqlite::{Connection, OpenFlags, OptionalExtension};

    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("opening anchors DB {}", path.display()))?;
    conn.busy_timeout(Duration::from_millis(500))?;

    let mut lane_stmt = conn.prepare(
        "SELECT v.id, v.lane, v.created, v.entries, v.note
         FROM anchor_version v
         INNER JOIN (
             SELECT lane, MAX(id) AS max_id
             FROM anchor_version
             GROUP BY lane
         ) latest ON v.lane = latest.lane AND v.id = latest.max_id
         ORDER BY v.lane",
    )?;
    let mut item_stmt = conn.prepare("SELECT data FROM item WHERE impact = ?1")?;

    let rows = lane_stmt.query_map([], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, String>(4)?,
        ))
    })?;

    let mut lanes = BTreeMap::new();
    for row in rows {
        let (version, lane, created, entries_json, note) = row?;
        let slots: Vec<AnchorSlot> = serde_json::from_str(&entries_json)
            .with_context(|| format!("parsing anchor_version {version} ({lane})"))?;
        let mut resolved: Vec<(f64, Value)> = Vec::new();
        for slot in slots {
            if !slot.confirmed {
                continue;
            }
            let Some(impact_id) = slot.impact else {
                continue;
            };
            let item_json: Option<String> =
                item_stmt.query_row([&impact_id], |r| r.get(0)).optional()?;
            let item: Value = item_json
                .as_deref()
                .and_then(|s| serde_json::from_str(s).ok())
                .unwrap_or(Value::Null);
            let entry_id = item["entry"].as_str().map(str::to_owned);
            let title = item["title"]
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| impact_id.clone());
            resolved.push((
                slot.value,
                json!({
                    "value": slot.value,
                    "impact_id": impact_id,
                    "entry_id": entry_id,
                    "title": title,
                    "note": slot.note,
                }),
            ));
        }
        resolved.sort_by(|(a, _), (b, _)| a.total_cmp(b));
        lanes.insert(
            lane,
            json!({
                "version": version,
                "created": created,
                "note": note,
                "entries": resolved.into_iter().map(|(_, v)| v).collect::<Vec<_>>(),
            }),
        );
    }
    Ok(lanes)
}

// ---- music neighbors ----

#[derive(Deserialize)]
struct NrsMusicGrade {
    entry: String,
    title: String,
    #[allow(dead_code)]
    impact: String,
    music_base: f64,
    #[serde(default)]
    shared: Option<String>,
}

#[derive(Default)]
struct TrackAffinity {
    score: u32,
    best_weight: u32,
    primary: String,
    reasons: Vec<String>,
}

impl TrackAffinity {
    fn add(&mut self, weight: u32, reason: String) {
        if self.reasons.iter().any(|r| r == &reason) {
            return;
        }
        self.score = self.score.saturating_add(weight);
        if weight > self.best_weight || self.primary.is_empty() {
            self.best_weight = weight;
            self.primary = reason.clone();
        }
        self.reasons.push(reason);
    }
}

fn format_role_reason(role: &str, artist: &str) -> String {
    let r = role.trim();
    if r.is_empty()
        || r.eq_ignore_ascii_case("listed_artist")
        || r.eq_ignore_ascii_case("uploader")
        || r.eq_ignore_ascii_case("artist")
    {
        return artist.to_owned();
    }
    let mut chars = r.chars();
    let label = match chars.next() {
        Some(c) => format!("{}{}", c.to_uppercase(), chars.as_str().replace('_', " ")),
        None => String::new(),
    };
    format!("{label}: {artist}")
}

fn is_generic_artist(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    lower.is_empty() || lower == "various artists" || lower == "[unknown]"
}

fn credit_role_weight(role: &str) -> u32 {
    match role.trim().to_ascii_lowercase().as_str() {
        "composer" | "lyricist" | "vocal" | "vocals" | "arranger" | "producer" | "writer"
        | "written-by" => 4,
        _ => 2,
    }
}

/// Resolves a display name for each canonical entry id: user override in
/// `entry_display_name` first, else a primary alias on any member's source,
/// else the first alias found.
async fn resolve_component_names(
    db: &musiclib_rs::musicdb::MusicDb,
    canon_ids: &[i64],
    identity: &SoftIdentityProjection,
) -> HashMap<i64, String> {
    if canon_ids.is_empty() {
        return HashMap::new();
    }
    let mut member_to_canon: HashMap<i64, i64> = HashMap::new();
    let mut all_members: Vec<i64> = Vec::new();
    for &c in canon_ids {
        for m in identity_members(identity, c) {
            if member_to_canon.insert(m, c).is_none() {
                all_members.push(m);
            }
        }
    }
    let mut names: HashMap<i64, String> = HashMap::new();
    if let Ok(overrides) = db.display_names(&all_members).await {
        for (m, name) in overrides {
            if let Some(&c) = member_to_canon.get(&m) {
                names.entry(c).or_insert(name);
            }
        }
    }
    let missing_members: Vec<i64> = all_members
        .iter()
        .copied()
        .filter(|m| {
            member_to_canon
                .get(m)
                .is_some_and(|c| !names.contains_key(c))
        })
        .collect();
    if missing_members.is_empty() {
        return names;
    }
    let Ok(sources) = db.source_rows_by_entry_ids(&missing_members).await else {
        return names;
    };
    let mut pair_to_canon: HashMap<(String, String), i64> = HashMap::new();
    let mut pairs: Vec<(String, String)> = Vec::new();
    for s in sources {
        if let Some(&c) = member_to_canon.get(&s.entry_id) {
            let p = (s.source, s.identifier);
            if pair_to_canon.insert(p.clone(), c).is_none() {
                pairs.push(p);
            }
        }
    }
    let Ok(aliases) = db.alias_rows_for_pairs(&pairs).await else {
        return names;
    };
    let mut best: HashMap<i64, (bool, String)> = HashMap::new();
    for a in aliases {
        let Some(&c) = pair_to_canon.get(&(a.source, a.identifier)) else {
            continue;
        };
        if names.contains_key(&c) || a.name.trim().is_empty() {
            continue;
        }
        match best.get(&c) {
            Some((true, _)) => {}
            Some((false, _)) if !a.primary_alias => {}
            _ => {
                best.insert(c, (a.primary_alias, a.name));
            }
        }
    }
    for (c, (_, name)) in best {
        names.entry(c).or_insert(name);
    }
    names
}

/// Graded NRS tracks annotated with relatedness to `entry_id` (same artist,
/// album, credits, playlist, 2-hop collaborators, related editions, and NRS
/// relations) so the quick-rate panel can show context-aware neighbors as the
/// slider moves.
async fn neighbors(state: &Arc<AppState>, entry_id: i64) -> Result<Value, BridgeError> {
    let db = &state.db;
    let (identity, editions) = db.display_projections_around(&[entry_id]).await?;
    let canonical = identity.component_of(entry_id).unwrap_or(entry_id);
    let target = editions.rank_target(canonical);
    let target_members = identity_members(&identity, target);
    let target_members_set: HashSet<i64> = target_members.iter().copied().collect();

    let pool = nrs_pool::get(state, false)
        .await
        .map_err(BridgeError::Nrs)?;
    let target_nrs_ids = bound_nrs_ids(state, &pool, &target_members);
    let target_nrs_set: HashSet<String> = target_nrs_ids.iter().cloned().collect();

    let grades_path = match target_nrs_ids.first() {
        Some(id) => format!("music-grades?for={}", urlencoding::encode(id)),
        None => "music-grades".to_owned(),
    };
    let grades_val = nrs_get(state, &grades_path)
        .await
        .map_err(BridgeError::Nrs)?;
    let grades: Vec<NrsMusicGrade> = serde_json::from_value(grades_val)
        .map_err(|e| BridgeError::Nrs(anyhow!("decoding NRS music-grades: {e}")))?;

    // Map graded NRS entry IDs <-> library entries (expanded across each
    // graded track's soft-identity component for O(1) lookups below).
    let grade_nrs_set: HashSet<&str> = grades
        .iter()
        .filter(|g| !target_nrs_set.contains(&g.entry))
        .map(|g| g.entry.as_str())
        .collect();
    let mut nrs_to_lib: HashMap<String, i64> = HashMap::new();
    let mut graded_lib_seeds: Vec<i64> = Vec::new();
    for (&lib_id, bound) in &pool.bound {
        if grade_nrs_set.contains(bound.nrs_id.as_str()) {
            nrs_to_lib.entry(bound.nrs_id.clone()).or_insert(lib_id);
            graded_lib_seeds.push(lib_id);
        }
    }
    let mut graded_by_member: HashMap<i64, Vec<String>> = HashMap::new();
    if !graded_lib_seeds.is_empty() {
        let (g_id, _) = db.display_projections_around(&graded_lib_seeds).await?;
        for (&lib_id, bound) in &pool.bound {
            if !grade_nrs_set.contains(bound.nrs_id.as_str()) {
                continue;
            }
            for member in identity_members(&g_id, lib_id) {
                let list = graded_by_member.entry(member).or_default();
                if !list.contains(&bound.nrs_id) {
                    list.push(bound.nrs_id.clone());
                }
            }
        }
    }

    let mut affinities: HashMap<String, TrackAffinity> = HashMap::new();
    let mut bump_lib = |lib_id: i64, weight: u32, reason: &str| {
        if let Some(nrs_ids) = graded_by_member.get(&lib_id) {
            for nrs_id in nrs_ids {
                affinities
                    .entry(nrs_id.clone())
                    .or_default()
                    .add(weight, reason.to_owned());
            }
        }
    };

    // 1. Related editions / covers / remixes in the musiclib relation graph.
    if let Ok(rels) = db.relation_graph_around(target).await {
        for r in rels {
            if !target_members_set.contains(&r.entry_a) {
                bump_lib(r.entry_a, 10, "Related edition");
            }
            if !target_members_set.contains(&r.entry_b) {
                bump_lib(r.entry_b, 10, "Related edition");
            }
        }
    }

    let target_sources = db.source_rows_by_entry_ids(&target_members).await?;
    let target_pairs: Vec<(String, String)> = target_sources
        .into_iter()
        .map(|s| (s.source, s.identifier))
        .collect();
    let target_pair_set: HashSet<(String, String)> = target_pairs.iter().cloned().collect();

    // 2. Direct artists & credits (main artists + composers/vocalists/arrangers/etc.),
    //    plus 2-hop collaborators of the track's main artists.
    let mut direct_artist_canon_set: HashSet<i64> = HashSet::new();
    let mut main_artist_sample_tracks: Vec<(String, String)> = Vec::new();
    if !target_pairs.is_empty() {
        let track_contribs = db.contrib_rows_for_track_pairs(&target_pairs).await?;
        let raw_artist_pairs: Vec<(String, String)> = track_contribs
            .iter()
            .map(|c| (c.artist_source.clone(), c.artist_identifier.clone()))
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        if !raw_artist_pairs.is_empty() {
            let pair_to_entry: HashMap<(String, String), i64> = db
                .source_rows_for_pairs(&raw_artist_pairs)
                .await?
                .into_iter()
                .map(|s| ((s.source, s.identifier), s.entry_id))
                .collect();
            let artist_entry_ids: Vec<i64> = pair_to_entry.values().copied().collect();
            if !artist_entry_ids.is_empty() {
                let (a_id, _) = db.display_projections_around(&artist_entry_ids).await?;
                // Per canonical artist: (is_main, role)
                let mut artist_meta: HashMap<i64, (bool, String)> = HashMap::new();
                for c in &track_contribs {
                    let Some(&aid) =
                        pair_to_entry.get(&(c.artist_source.clone(), c.artist_identifier.clone()))
                    else {
                        continue;
                    };
                    let canon = a_id.component_of(aid).unwrap_or(aid);
                    let entry = artist_meta
                        .entry(canon)
                        .or_insert_with(|| (c.main_artist, c.role.clone()));
                    if c.main_artist {
                        entry.0 = true;
                    }
                }
                let canon_ids: Vec<i64> = artist_meta.keys().copied().collect();
                let artist_names = resolve_component_names(db, &canon_ids, &a_id).await;

                // Expand each non-generic artist across its soft-identity component.
                let mut member_to_canon: HashMap<i64, i64> = HashMap::new();
                let mut all_artist_members: Vec<i64> = Vec::new();
                for &canon in &canon_ids {
                    direct_artist_canon_set.insert(canon);
                    if artist_names
                        .get(&canon)
                        .is_some_and(|n| is_generic_artist(n))
                    {
                        continue;
                    }
                    for m in identity_members(&a_id, canon) {
                        member_to_canon.insert(m, canon);
                        all_artist_members.push(m);
                    }
                }
                let expanded_artist_sources =
                    db.source_rows_by_entry_ids(&all_artist_members).await?;
                let mut pair_to_canon: HashMap<(String, String), i64> = HashMap::new();
                let mut expanded_pairs: Vec<(String, String)> = Vec::new();
                for s in expanded_artist_sources {
                    if let Some(&canon) = member_to_canon.get(&s.entry_id) {
                        let pair = (s.source, s.identifier);
                        if pair_to_canon.insert(pair.clone(), canon).is_none() {
                            expanded_pairs.push(pair);
                        }
                    }
                }
                if !expanded_pairs.is_empty() {
                    let artist_contribs = db.contrib_rows_for_artist_pairs(&expanded_pairs).await?;
                    let mut track_pairs_to_resolve: Vec<(String, String)> = Vec::new();
                    let mut seen_track_pairs: HashSet<(String, String)> = HashSet::new();
                    for c in &artist_contribs {
                        let tp = (c.source.clone(), c.identifier.clone());
                        if seen_track_pairs.insert(tp.clone()) {
                            track_pairs_to_resolve.push(tp.clone());
                            // Collect sample tracks by main artists for 2-hop collaborator lookup.
                            if !target_pair_set.contains(&tp)
                                && main_artist_sample_tracks.len() < 120
                                && pair_to_canon
                                    .get(&(c.artist_source.clone(), c.artist_identifier.clone()))
                                    .and_then(|canon| artist_meta.get(canon))
                                    .is_some_and(|(is_main, _)| *is_main)
                            {
                                main_artist_sample_tracks.push(tp);
                            }
                        }
                    }
                    let track_entry_map: HashMap<(String, String), i64> = db
                        .source_rows_for_pairs(&track_pairs_to_resolve)
                        .await?
                        .into_iter()
                        .map(|s| ((s.source, s.identifier), s.entry_id))
                        .collect();
                    for c in &artist_contribs {
                        let Some(&track_entry) =
                            track_entry_map.get(&(c.source.clone(), c.identifier.clone()))
                        else {
                            continue;
                        };
                        let Some(&canon) = pair_to_canon
                            .get(&(c.artist_source.clone(), c.artist_identifier.clone()))
                        else {
                            continue;
                        };
                        let Some((target_is_main, target_role)) = artist_meta.get(&canon) else {
                            continue;
                        };
                        let name = artist_names
                            .get(&canon)
                            .map(String::as_str)
                            .unwrap_or("Same artist");
                        if *target_is_main && c.main_artist {
                            bump_lib(track_entry, 6, name);
                        } else if *target_is_main {
                            bump_lib(track_entry, 5, name);
                        } else {
                            let label = format_role_reason(target_role, name);
                            bump_lib(track_entry, credit_role_weight(target_role), &label);
                        }
                    }
                }
            }
        }
    }

    // 3. Same album / release (sibling tracks on any release holding target).
    if !target_pairs.is_empty() {
        let parents = db.child_rows_for_child_pairs(&target_pairs).await?;
        let parent_pairs: Vec<(String, String)> = parents
            .into_iter()
            .map(|c| (c.parent_source, c.parent_identifier))
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        if !parent_pairs.is_empty() {
            let parent_entries: Vec<i64> = db
                .source_rows_for_pairs(&parent_pairs)
                .await?
                .into_iter()
                .map(|s| s.entry_id)
                .collect();
            if !parent_entries.is_empty() {
                let (p_id, _) = db.display_projections_around(&parent_entries).await?;
                let expanded_parents: Vec<i64> = parent_entries
                    .iter()
                    .flat_map(|&id| identity_members(&p_id, id))
                    .collect::<HashSet<_>>()
                    .into_iter()
                    .collect();
                let expanded_parent_pairs: Vec<(String, String)> = db
                    .source_rows_by_entry_ids(&expanded_parents)
                    .await?
                    .into_iter()
                    .map(|s| (s.source, s.identifier))
                    .collect();
                let siblings = db
                    .child_rows_for_parent_pairs(&expanded_parent_pairs)
                    .await?;
                let sibling_pairs: Vec<(String, String)> = siblings
                    .into_iter()
                    .map(|c| (c.child_source, c.child_identifier))
                    .collect::<HashSet<_>>()
                    .into_iter()
                    .collect();
                for s in db.source_rows_for_pairs(&sibling_pairs).await? {
                    bump_lib(s.entry_id, 5, "Same album");
                }
            }
        }
    }

    // 4. Same user playlist(s).
    if let Ok(playlists) = db.playlists().await {
        for pl in playlists {
            let Ok(items) = db.playlist_items(pl.id).await else {
                continue;
            };
            let contains_target = items
                .iter()
                .filter_map(|i| i.entry_id)
                .any(|id| target_members_set.contains(&id));
            if !contains_target {
                continue;
            }
            let label = format!("Playlist: {}", pl.name);
            for item in items {
                if let Some(id) = item.entry_id {
                    if !target_members_set.contains(&id) {
                        bump_lib(id, 3, &label);
                    }
                }
            }
        }
    }

    // 5. 2-hop collaborators / similar artists (artists frequently credited
    //    alongside this track's main artists).
    if !main_artist_sample_tracks.is_empty() {
        let co_contribs = db
            .contrib_rows_for_track_pairs(&main_artist_sample_tracks)
            .await?;
        let co_pairs: Vec<(String, String)> = co_contribs
            .iter()
            .map(|c| (c.artist_source.clone(), c.artist_identifier.clone()))
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        if !co_pairs.is_empty() {
            let co_pair_to_entry: HashMap<(String, String), i64> = db
                .source_rows_for_pairs(&co_pairs)
                .await?
                .into_iter()
                .map(|s| ((s.source, s.identifier), s.entry_id))
                .collect();
            let co_entry_ids: Vec<i64> = co_pair_to_entry.values().copied().collect();
            if !co_entry_ids.is_empty() {
                let (c_id, _) = db.display_projections_around(&co_entry_ids).await?;
                let mut co_track_counts: HashMap<i64, HashSet<(String, String)>> = HashMap::new();
                for c in &co_contribs {
                    let Some(&aid) = co_pair_to_entry
                        .get(&(c.artist_source.clone(), c.artist_identifier.clone()))
                    else {
                        continue;
                    };
                    let canon = c_id.component_of(aid).unwrap_or(aid);
                    if direct_artist_canon_set.contains(&canon) {
                        continue;
                    }
                    co_track_counts
                        .entry(canon)
                        .or_default()
                        .insert((c.source.clone(), c.identifier.clone()));
                }
                let mut ranked_collabs: Vec<(i64, usize)> = co_track_counts
                    .into_iter()
                    .map(|(canon, tracks)| (canon, tracks.len()))
                    .collect();
                ranked_collabs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
                ranked_collabs.truncate(12);

                let collab_ids: Vec<i64> = ranked_collabs.iter().map(|&(id, _)| id).collect();
                let collab_names = resolve_component_names(db, &collab_ids, &c_id).await;
                let collab_counts: HashMap<i64, usize> = ranked_collabs.into_iter().collect();

                let mut member_to_collab: HashMap<i64, i64> = HashMap::new();
                let mut collab_members: Vec<i64> = Vec::new();
                for &canon in &collab_ids {
                    if collab_names
                        .get(&canon)
                        .is_some_and(|n| is_generic_artist(n))
                    {
                        continue;
                    }
                    for m in identity_members(&c_id, canon) {
                        member_to_collab.insert(m, canon);
                        collab_members.push(m);
                    }
                }
                let collab_sources = db.source_rows_by_entry_ids(&collab_members).await?;
                let mut collab_pair_to_canon: HashMap<(String, String), i64> = HashMap::new();
                let mut collab_artist_pairs: Vec<(String, String)> = Vec::new();
                for s in collab_sources {
                    if let Some(&canon) = member_to_collab.get(&s.entry_id) {
                        let pair = (s.source, s.identifier);
                        if collab_pair_to_canon.insert(pair.clone(), canon).is_none() {
                            collab_artist_pairs.push(pair);
                        }
                    }
                }
                if !collab_artist_pairs.is_empty() {
                    let collab_tracks = db
                        .contrib_rows_for_artist_pairs(&collab_artist_pairs)
                        .await?;
                    let c_track_pairs: Vec<(String, String)> = collab_tracks
                        .iter()
                        .map(|c| (c.source.clone(), c.identifier.clone()))
                        .collect::<HashSet<_>>()
                        .into_iter()
                        .collect();
                    let c_track_map: HashMap<(String, String), i64> = db
                        .source_rows_for_pairs(&c_track_pairs)
                        .await?
                        .into_iter()
                        .map(|s| ((s.source, s.identifier), s.entry_id))
                        .collect();
                    for c in &collab_tracks {
                        let Some(&track_entry) =
                            c_track_map.get(&(c.source.clone(), c.identifier.clone()))
                        else {
                            continue;
                        };
                        let Some(&canon) = collab_pair_to_canon
                            .get(&(c.artist_source.clone(), c.artist_identifier.clone()))
                        else {
                            continue;
                        };
                        let name = collab_names
                            .get(&canon)
                            .map(String::as_str)
                            .unwrap_or("Collaborator");
                        let shared_n = collab_counts.get(&canon).copied().unwrap_or(1);
                        let weight = if shared_n >= 3 { 3 } else { 2 };
                        bump_lib(track_entry, weight, &format!("Collab: {name}"));
                    }
                }
            }
        }
    }

    // 6. Merge NRS-side shared relations (anime / franchise / remix) and build output.
    let mut out = Vec::with_capacity(grades.len());
    for g in grades {
        if target_nrs_set.contains(&g.entry) {
            continue;
        }
        let mut aff = affinities.remove(&g.entry).unwrap_or_default();
        if let Some(shared) = g.shared {
            let weight = if shared == "Remix" { 8 } else { 4 };
            aff.add(weight, shared);
        }
        out.push(json!({
            "nrs_id": g.entry,
            "entry_id": nrs_to_lib.get(&g.entry).copied(),
            "title": g.title,
            "music_base": g.music_base,
            "affinity": aff.score,
            "reason": if aff.primary.is_empty() { Value::Null } else { Value::String(aff.primary) },
            "reasons": aff.reasons,
        }));
    }

    Ok(json!({
        "available": true,
        "target_nrs_id": target_nrs_ids.first(),
        "neighbors": out,
    }))
}

/// `/api/nrs/v1/{rest}` -> the NRS app's `/api/v1/{rest}`, status and body
/// passed through.
async fn proxy(
    state: &Arc<AppState>,
    method: &Method,
    rest: &str,
    query: &str,
    body: Bytes,
) -> HyperResponse {
    let Ok(nrs_method) = reqwest::Method::from_bytes(method.as_str().as_bytes()) else {
        return respond::method_not_allowed();
    };
    let mut url = nrs_url(state, rest);
    if !query.is_empty() {
        url = format!("{url}?{query}");
    }
    let mut request = state.nrs_bridge.client.request(nrs_method, url);
    if !body.is_empty() {
        request = request
            .header("Content-Type", "application/json")
            .body(body.to_vec());
    }
    let response = match request.send().await {
        Ok(r) => r,
        Err(e) => return BridgeError::Nrs(e.into()).response(),
    };
    let status =
        StatusCode::from_u16(response.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    // A write may bind entries (approving a suggestion adds its target), so
    // the pool's bindings can't be trusted until it's rebuilt.
    if *method != Method::GET && status.is_success() {
        nrs_pool::invalidate(state);
    }
    match response.bytes().await {
        Ok(bytes) => hyper::Response::builder()
            .status(status)
            .header("Content-Type", "application/json")
            .body(respond::full(bytes))
            .expect("response builder"),
        Err(e) => BridgeError::Nrs(e.into()).response(),
    }
}

// ---- library side: which entry a play ranks ----

/// Every identity member of every edition whose plays count toward
/// `target`: the target itself and the degenerate editions folding into
/// it.
fn folded_members(
    identity: &SoftIdentityProjection,
    editions: &EditionProjection,
    target: i64,
) -> Vec<i64> {
    editions
        .members_of(target)
        .into_iter()
        .filter(|&m| editions.rank_target(m) == target)
        .flat_map(|m| identity_members(identity, m))
        .collect()
}

fn identity_members(identity: &SoftIdentityProjection, id: i64) -> Vec<i64> {
    let canonical = identity.component_of(id).unwrap_or(id);
    identity
        .members_by_component
        .get(&canonical)
        .cloned()
        .unwrap_or_else(|| vec![canonical])
}

/// The NRS entry bound to any of `members` (one identity's entries).
fn bound_nrs_id(state: &AppState, pool: &NrsPool, members: &[i64]) -> Option<String> {
    bound_nrs_ids(state, pool, members).into_iter().next()
}

/// Every NRS entry bound to one of `members`, `bound_nrs_id`'s first. More
/// than one means the identity was linked after several of its entries
/// were bound separately.
fn bound_nrs_ids(state: &AppState, pool: &NrsPool, members: &[i64]) -> Vec<String> {
    let adopted = state.nrs_bridge.adopted.lock().expect("adopted lock");
    let mut ids: Vec<String> = Vec::new();
    for m in members {
        let id = adopted
            .get(m)
            .cloned()
            .or_else(|| pool.bound.get(m).map(|b| b.nrs_id.clone()));
        if let Some(id) = id.filter(|id| !ids.contains(id)) {
            ids.push(id);
        }
    }
    ids
}

// ---- now playing ----

async fn now_playing(
    state: &Arc<AppState>,
    entry_id: i64,
    release: Option<i64>,
) -> Result<Value, BridgeError> {
    let db = &state.db;
    let seeds: Vec<i64> = std::iter::once(entry_id).chain(release).collect();
    let (identity, editions) = db.display_projections_around(&seeds).await?;
    let canonical = identity.component_of(entry_id).unwrap_or(entry_id);
    let target = editions.rank_target(canonical);
    let mut ids = vec![entry_id, target];
    ids.extend(release);
    let summaries = entry_summaries_with(db, &ids, &identity, &editions).await?;
    let Some(playing) = summaries.get(&entry_id) else {
        return Err(BridgeError::NotFound);
    };
    let target_summary = summaries.get(&target);
    let listening = db
        .play_totals(&folded_members(&identity, &editions, target), EXPORT_TARGET)
        .await?;

    let mut out = json!({
        "playing": { "entry_id": entry_id, "title": playing.title },
        "target": {
            "entry_id": target,
            "title": target_summary.and_then(|s| s.title.clone()),
            "entry_type": target_summary.map(|s| s.entry_type.clone()),
            "folded": target != canonical,
            "transformation": playing
                .editions
                .iter()
                .find(|e| e.is_current)
                .and_then(|e| e.transformation.clone()),
        },
        "listening": listening,
    });
    let release_entry = release.and_then(|r| summaries.get(&r)).map(|s| {
        (
            s.entry_id,
            s.title.clone(),
            identity_members(&identity, s.entry_id),
        )
    });
    out["nrs"] = match nrs_part(state, &identity_members(&identity, target), release_entry).await {
        Ok(v) => v,
        Err(e) => {
            json!({ "available": false, "nrs_url": state.nrs_url, "error": format!("{e:#}") })
        }
    };
    // The MV to grade: NRS's pick when it has one, else the target's own
    // YouTube videos (an entry not in NRS yet has no NRS media at all).
    let no_videos = out["nrs"]["videos"].as_array().is_none_or(|v| v.is_empty());
    if out["nrs"]["available"] == true && no_videos {
        out["nrs"]["videos"] = target_summary
            .into_iter()
            .flat_map(|s| &s.sources)
            .filter(|s| s.source == "youtube")
            .filter_map(|s| s.identifier.strip_prefix("https://youtu.be/"))
            .map(|id| json!({ "youtube": id, "label": "YouTube" }))
            .collect();
    }
    Ok(out)
}

/// The duplicate warning's view of `bound` (one identity's NRS entries):
/// nothing unless there are several.
async fn duplicate_views(state: &AppState, bound: &[String]) -> anyhow::Result<Vec<Value>> {
    let mut views = Vec::new();
    if bound.len() < 2 {
        return Ok(views);
    }
    for id in bound {
        let detail = nrs_get(state, &entry_path(id, "")).await?;
        views.push(json!({
            "id": id,
            "title": detail["entry"]["title"],
            "store_id": detail["entry"]["store_id"],
            "link": entry_link(state, id),
            "impacts": detail["impacts"].as_array().map_or(0, Vec::len),
            "relations": detail["relations"].as_array().map_or(0, Vec::len),
        }));
    }
    Ok(views)
}

async fn duplicates(state: &Arc<AppState>, entry_id: i64) -> Result<Value, BridgeError> {
    let (identity, editions) = state.db.display_projections_around(&[entry_id]).await?;
    let canonical = identity.component_of(entry_id).unwrap_or(entry_id);
    let target = editions.rank_target(canonical);
    let pool = nrs_pool::get(state, false)
        .await
        .map_err(BridgeError::Nrs)?;
    let bound = bound_nrs_ids(state, &pool, &identity_members(&identity, target));
    let duplicates = duplicate_views(state, &bound)
        .await
        .map_err(BridgeError::Nrs)?;
    Ok(json!({ "target": target, "duplicates": duplicates }))
}

/// One NRS entry as the drawer shows it: id, link, score, impacts, the
/// profile slots it's expected to fill, and the checks it still fails.
async fn nrs_entry_view(state: &AppState, nrs_id: &str) -> anyhow::Result<Value> {
    let detail = nrs_get(state, &entry_path(nrs_id, "")).await?;
    // Unscored entries still have a score breakdown (V = 0); a failure here
    // shouldn't hide the entry's impacts.
    let score = nrs_get(state, &entry_path(nrs_id, "/score"))
        .await
        .map(|s| {
            json!({
                "value": s["value"],
                "rank": s["rank"],
                "total": s["total"],
                "kind": s["kind"],
                "kind_rank": s["kind_rank"],
                "kind_total": s["kind_total"],
            })
        })
        .unwrap_or(Value::Null);
    Ok(json!({
        "id": nrs_id,
        "title": detail["entry"]["title"],
        "kind": detail["entry"]["kind"],
        "link": entry_link(state, nrs_id),
        "score": score,
        "impacts": detail["impacts"],
        "profile": detail["checks"]["profile"],
        "issues": detail["checks"]["issues"],
    }))
}

async fn nrs_part(
    state: &Arc<AppState>,
    target_members: &[i64],
    release: Option<(i64, Option<String>, Vec<i64>)>,
) -> anyhow::Result<Value> {
    let pool = nrs_pool::get(state, false).await?;
    let bound = bound_nrs_ids(state, &pool, target_members);
    let nrs_id = bound.first().cloned();
    let duplicates = duplicate_views(state, &bound).await?;
    let mut entry = Value::Null;
    let mut videos = Value::Array(Vec::new());
    let mut albums: Vec<Value> = Vec::new();
    let mut album_ids: HashSet<String> = HashSet::new();
    if let Some(id) = &nrs_id {
        entry = nrs_entry_view(state, id).await?;
        let media = nrs_get(state, &entry_path(id, "/media")).await?;
        videos = media["videos"].clone();
        for album in media["albums"].as_array().into_iter().flatten() {
            let Some(album_id) = album["id"].as_str() else {
                continue;
            };
            if album_ids.insert(album_id.to_owned()) {
                let mut view = nrs_entry_view(state, album_id).await?;
                view["entry_id"] = Value::Null;
                view["from_release"] = false.into();
                albums.push(view);
            }
        }
    }
    if let Some((release_id, title, members)) = release {
        match bound_nrs_id(state, &pool, &members) {
            Some(album_id) => {
                if let Some(view) = albums
                    .iter_mut()
                    .find(|a| a["id"].as_str() == Some(album_id.as_str()))
                {
                    view["entry_id"] = release_id.into();
                    view["from_release"] = true.into();
                } else {
                    let mut view = nrs_entry_view(state, &album_id).await?;
                    view["entry_id"] = release_id.into();
                    view["from_release"] = true.into();
                    albums.insert(0, view);
                }
            }
            None => albums.insert(
                0,
                json!({ "id": null, "entry_id": release_id, "title": title, "from_release": true }),
            ),
        }
        albums.sort_by_key(|a| !a["from_release"].as_bool().unwrap_or(false));
    }
    Ok(json!({
        "available": true,
        "nrs_url": state.nrs_url,
        "entry": entry,
        "duplicates": duplicates,
        "videos": videos,
        "albums": albums,
    }))
}

// ---- scoring ----

#[derive(Deserialize)]
struct ScoreRequest {
    /// The NRS entry to score, when it's already bound.
    nrs_id: Option<String>,
    /// Else the library entry to bind (and score).
    entry_id: Option<i64>,
    /// Profile impacts to upsert: one per kind (`music`, `visual`), the
    /// entry's existing one edited when it has one.
    #[serde(default)]
    set: Vec<Map<String, Value>>,
    /// The id of the entry's own visual impact to remove.
    remove_visual: Option<String>,
    /// Impacts to add as new ones (a response such as `nei`).
    #[serde(default)]
    add: Vec<Map<String, Value>>,
}

/// A score the edge queued (docs/plan-edge-server.md), sent to NRS now.
/// An NRS that can't be reached is worth retrying; one that turns the score
/// down won't take it later either.
pub(crate) async fn score_from_edge(
    state: &Arc<AppState>,
    request: &Value,
) -> Result<(), musiclib_rs::player::ops::OpError> {
    use musiclib_rs::player::ops::OpError;
    if status(state).await["available"] != json!(true) {
        return Err(OpError::Internal("the NRS app isn't reachable".into()));
    }
    let body = serde_json::to_vec(request).map_err(|e| OpError::Invalid(e.to_string()))?;
    match score(state, &body).await {
        Ok(_) => Ok(()),
        Err(BridgeError::BadRequest(m)) => Err(OpError::Invalid(m)),
        Err(BridgeError::NotFound) => Err(OpError::Invalid("not found in NRS".into())),
        Err(BridgeError::Nrs(e)) => Err(OpError::Invalid(format!("NRS: {e:#}"))),
        Err(BridgeError::Internal(e)) => Err(OpError::Internal(format!("{e:#}"))),
    }
}

async fn score(state: &Arc<AppState>, body: &[u8]) -> Result<Value, BridgeError> {
    let request: ScoreRequest = serde_json::from_slice(body)
        .map_err(|e| BridgeError::BadRequest(format!("bad score request: {e}")))?;
    for impact in request.set.iter().chain(&request.add) {
        let Some(kind) = impact.get("kind").and_then(Value::as_str) else {
            return Err(BridgeError::BadRequest("every impact needs a kind".into()));
        };
        if request.remove_visual.is_some() && kind == "visual" {
            return Err(BridgeError::BadRequest(
                "cannot save and remove a visual grade at the same time".into(),
            ));
        }
    }
    if request.remove_visual.is_some() && request.nrs_id.is_none() {
        return Err(BridgeError::BadRequest(
            "removing a visual grade requires nrs_id".into(),
        ));
    }
    let nrs_id = match (request.nrs_id, request.entry_id) {
        (Some(id), _) => id,
        (None, Some(entry_id)) => bind(state, entry_id).await.map_err(BridgeError::Nrs)?,
        (None, None) => {
            return Err(BridgeError::BadRequest("give nrs_id or entry_id".into()));
        }
    };
    let detail = nrs_get(state, &entry_path(&nrs_id, ""))
        .await
        .map_err(BridgeError::Nrs)?;
    if let Some(impact_id) = request.remove_visual.as_deref()
        && let Some(impact) = detail["impacts"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|impact| impact["id"].as_str() == Some(impact_id))
    {
        if impact["kind"].as_str() != Some("visual") || !impact["shared"].is_null() {
            return Err(BridgeError::BadRequest(
                "only an unshared visual grade can be removed here".into(),
            ));
        }
        nrs_call(
            state,
            reqwest::Method::DELETE,
            &entry_path(
                &nrs_id,
                &format!("/impacts/{}", urlencoding::encode(impact_id)),
            ),
            None,
        )
        .await
        .map_err(BridgeError::Nrs)?;
    }
    for fields in &request.set {
        let kind = fields["kind"].as_str().expect("checked above");
        let existing = own_impact(&detail, kind);
        let result = match existing {
            Some(impact) => {
                let mut merged = string_fields(&impact["params"]);
                merged.extend(string_fields(&Value::Object(fields.clone())));
                put_impact(state, &nrs_id, &impact, &merged).await
            }
            None => post_impact(state, &nrs_id, &detail, fields).await,
        };
        result.map_err(BridgeError::Nrs)?;
    }
    for fields in &request.add {
        post_impact(state, &nrs_id, &detail, fields)
            .await
            .map_err(BridgeError::Nrs)?;
    }
    Ok(json!({ "nrs_id": nrs_id, "link": entry_link(state, &nrs_id) }))
}

/// Binds library entry `entry_id` to NRS (NRS resolves it through the store
/// protocol and finds any entry already bound to one of its URLs).
async fn bind(state: &Arc<AppState>, entry_id: i64) -> anyhow::Result<String> {
    let response = nrs_call(
        state,
        reqwest::Method::POST,
        "entries/adopt",
        Some(&json!({ "store": "music", "store_id": entry_id.to_string() })),
    )
    .await?;
    let nrs_id = response["id"]
        .as_str()
        .ok_or_else(|| anyhow!("NRS adopt returned no id"))?
        .to_owned();
    state
        .nrs_bridge
        .adopted
        .lock()
        .expect("adopted lock")
        .insert(entry_id, nrs_id.clone());
    nrs_pool::invalidate(state);
    info!("bound library entry {entry_id} to NRS entry {nrs_id}");
    Ok(nrs_id)
}

/// The entry's impact of `kind` to edit: its own one first, else a shared
/// one (edited for every member, as NRS's own form does).
fn own_impact(detail: &Value, kind: &str) -> Option<Value> {
    let of_kind: Vec<&Value> = detail["impacts"]
        .as_array()?
        .iter()
        .filter(|i| i["kind"].as_str() == Some(kind))
        .collect();
    of_kind
        .iter()
        .find(|i| i["shared"].is_null())
        .or(of_kind.first())
        .map(|i| (*i).clone())
}

/// NRS impact forms are string maps; stored params may hold numbers.
fn string_fields(value: &Value) -> BTreeMap<String, String> {
    value
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(k, v)| {
            let s = match v {
                Value::String(s) => s.clone(),
                Value::Number(n) => n.to_string(),
                Value::Bool(b) => b.to_string(),
                _ => return None,
            };
            Some((k.clone(), s))
        })
        .collect()
}

/// The profile slot's defaults for `kind` (e.g. a track's `visual_kind`),
/// so a new impact starts the way NRS's own form starts it.
fn slot_defaults(detail: &Value, kind: &str) -> BTreeMap<String, String> {
    detail["checks"]["profile"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|slot| slot["kind"].as_str() == Some(kind))
        .flat_map(|slot| slot["defaults"].as_array().cloned().unwrap_or_default())
        .filter_map(|pair| Some((pair[0].as_str()?.to_owned(), pair[1].as_str()?.to_owned())))
        .collect()
}

async fn post_impact(
    state: &AppState,
    nrs_id: &str,
    detail: &Value,
    fields: &Map<String, Value>,
) -> anyhow::Result<()> {
    let kind = fields["kind"].as_str().unwrap_or_default();
    let mut body = slot_defaults(detail, kind);
    body.extend(string_fields(&Value::Object(fields.clone())));
    nrs_call(
        state,
        reqwest::Method::POST,
        &entry_path(nrs_id, "/impacts"),
        Some(&json!(body)),
    )
    .await?;
    Ok(())
}

async fn put_impact(
    state: &AppState,
    nrs_id: &str,
    impact: &Value,
    fields: &BTreeMap<String, String>,
) -> anyhow::Result<()> {
    let impact_id = impact["id"]
        .as_str()
        .ok_or_else(|| anyhow!("NRS impact without an id"))?;
    nrs_call(
        state,
        reqwest::Method::PUT,
        &entry_path(
            nrs_id,
            &format!("/impacts/{}", urlencoding::encode(impact_id)),
        ),
        Some(&json!(fields)),
    )
    .await?;
    Ok(())
}

// ---- merging ----

#[derive(Deserialize)]
struct MergeRequest {
    /// The NRS entry that goes away.
    from: String,
    /// The one that stays.
    into: String,
    /// Without it, only the plans are returned and nothing is written.
    #[serde(default)]
    apply: bool,
}

/// Impact kinds the drawer keeps one of per entry (`score`'s `set`):
/// after a merge, `into`'s own one stays and `from`'s goes.
const PROFILE_KINDS: &[&str] = &["music", "visual"];

/// What this bridge removes from a merged entry, beyond NRS's union.
#[derive(Default, serde::Serialize)]
struct MergeCleanup {
    /// `from`'s impacts of a `PROFILE_KINDS` kind `into` has its own of.
    drop_impacts: Vec<Value>,
    /// `from`'s consumed time, added onto `into`'s consumed impact.
    consumed: Option<ConsumedSum>,
    /// `from`'s relations that repeat one of `into`'s once merged.
    drop_relations: Vec<Value>,
}

#[derive(serde::Serialize)]
struct ConsumedSum {
    /// `into`'s consumed impact, which keeps the sum.
    #[serde(skip)]
    impact: Value,
    /// `from`'s consumed impacts, deleted once added.
    drop: Vec<String>,
    minutes_before: f64,
    minutes_after: f64,
}

fn own_impacts<'a>(detail: &'a Value, kind: &str) -> Vec<&'a Value> {
    detail["impacts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|i| i["kind"].as_str() == Some(kind) && i["shared"].is_null())
        .collect()
}

fn consumed_minutes(impact: &Value) -> f64 {
    string_fields(&impact["params"])
        .get("duration_minutes")
        .and_then(|m| m.parse().ok())
        .unwrap_or(0.0)
}

/// What merging `from` (detail `from_detail`) into `into` leaves
/// repeated, by the conventions `score` and `add_consumed_minutes` write
/// with: one music and one visual impact, and one consumed impact holding
/// all listening time. Relations repeat when kind, ends and transform are
/// the same once `from` reads as `into`.
fn merge_cleanup(from: &str, into: &str, from_detail: &Value, into_detail: &Value) -> MergeCleanup {
    let mut cleanup = MergeCleanup::default();
    for kind in PROFILE_KINDS {
        if !own_impacts(into_detail, kind).is_empty() {
            for impact in own_impacts(from_detail, kind) {
                cleanup.drop_impacts.push(json!({
                    "id": impact["id"],
                    "kind": impact["kind"],
                    "params": impact["params"],
                }));
            }
        }
    }
    let theirs = own_impacts(from_detail, CONSUMED_KIND);
    if let Some(ours) = own_impact(into_detail, CONSUMED_KIND).filter(|_| !theirs.is_empty()) {
        let before = consumed_minutes(&ours);
        cleanup.consumed = Some(ConsumedSum {
            minutes_after: before + theirs.iter().map(|i| consumed_minutes(i)).sum::<f64>(),
            minutes_before: before,
            drop: theirs
                .iter()
                .filter_map(|i| i["id"].as_str().map(str::to_owned))
                .collect(),
            impact: ours,
        });
    }
    let as_into = |id: &Value| -> String {
        let id = id.as_str().unwrap_or_default();
        if id == from {
            into.to_owned()
        } else {
            id.to_owned()
        }
    };
    let key = |r: &Value| {
        (
            r["kind"].to_string(),
            as_into(&r["from"]),
            as_into(&r["to"]),
            r["transform"].to_string(),
        )
    };
    let relations = |detail: &Value| detail["relations"].as_array().cloned().unwrap_or_default();
    let ours: HashSet<_> = relations(into_detail).iter().map(key).collect();
    for relation in relations(from_detail) {
        let between = relation["other"]["id"].as_str() == Some(into);
        if !between && ours.contains(&key(&relation)) {
            cleanup.drop_relations.push(json!({
                "id": relation["id"],
                "kind": relation["kind"],
                "other": relation["other"]["title"],
            }));
        }
    }
    cleanup
}

async fn merge(state: &Arc<AppState>, body: &[u8]) -> Result<Value, BridgeError> {
    let request: MergeRequest = serde_json::from_slice(body)
        .map_err(|e| BridgeError::BadRequest(format!("bad merge request: {e}")))?;
    let (from, into) = (request.from.as_str(), request.into.as_str());
    let merge_path = entry_path(from, "/merge");
    let preview = nrs_call(
        state,
        reqwest::Method::POST,
        &merge_path,
        Some(&json!({ "into": into, "apply": false })),
    )
    .await
    .map_err(BridgeError::Nrs)?;
    let from_detail = nrs_get(state, &entry_path(from, ""))
        .await
        .map_err(BridgeError::Nrs)?;
    let into_detail = nrs_get(state, &entry_path(into, ""))
        .await
        .map_err(BridgeError::Nrs)?;
    let cleanup = merge_cleanup(from, into, &from_detail, &into_detail);
    let blocked = preview["conflicts"]
        .as_array()
        .is_some_and(|c| !c.is_empty());
    if !request.apply || blocked {
        return Ok(json!({ "plan": preview, "cleanup": cleanup, "applied": false }));
    }

    let plan = nrs_call(
        state,
        reqwest::Method::POST,
        &merge_path,
        Some(&json!({
            "into": into,
            "apply": true,
            "note": "one identity in musiclib",
        })),
    )
    .await
    .map_err(BridgeError::Nrs)?;
    for (library_entry, nrs_id) in state
        .nrs_bridge
        .adopted
        .lock()
        .expect("adopted lock")
        .iter_mut()
    {
        if nrs_id == from {
            debug!("library entry {library_entry} now binds {into}");
            *nrs_id = into.to_owned();
        }
    }
    nrs_pool::invalidate(state);
    info!("merged NRS entry {from} into {into}");
    // The union is written; what follows only tidies it.
    let tidy = async {
        for impact in &cleanup.drop_impacts {
            let id = impact["id"].as_str().unwrap_or_default();
            nrs_call(
                state,
                reqwest::Method::DELETE,
                &entry_path(into, &format!("/impacts/{}", urlencoding::encode(id))),
                None,
            )
            .await?;
        }
        if let Some(sum) = &cleanup.consumed {
            set_consumed_minutes(state, into, &sum.impact, sum.minutes_after).await?;
            for id in &sum.drop {
                nrs_call(
                    state,
                    reqwest::Method::DELETE,
                    &entry_path(into, &format!("/impacts/{}", urlencoding::encode(id))),
                    None,
                )
                .await?;
            }
        }
        for relation in &cleanup.drop_relations {
            let id = relation["id"].as_str().unwrap_or_default();
            nrs_call(
                state,
                reqwest::Method::DELETE,
                &entry_path(into, &format!("/relations/{}", urlencoding::encode(id))),
                None,
            )
            .await?;
        }
        anyhow::Ok(())
    };
    tidy.await.map_err(|e| {
        BridgeError::Nrs(e.context(format!("merged {from} into {into}, but cleaning up failed")))
    })?;
    Ok(json!({ "plan": plan, "cleanup": cleanup, "applied": true }))
}

// ---- listening time ----

/// Runs `export_listening` every `EXPORT_EVERY`, for the server's lifetime.
/// An unreachable NRS app is the normal case when it isn't running, so it's
/// only logged at debug.
pub async fn export_listening_loop(state: Arc<AppState>) {
    tokio::time::sleep(FIRST_EXPORT_AFTER).await;
    loop {
        match export_listening(&state).await {
            Ok(0) => {}
            Ok(n) => info!("exported listening time to {n} NRS entr(y/ies)"),
            Err(e) => debug!("listening-time export skipped: {e:#}"),
        }
        tokio::time::sleep(EXPORT_EVERY).await;
    }
}

/// Adds each ranked edition's unexported listening time to its NRS
/// `music_consumed_progress` impact. Returns how many NRS entries got
/// time. Plays of unbound editions stay pending.
async fn export_listening(state: &Arc<AppState>) -> anyhow::Result<usize> {
    let _running = state.nrs_bridge.exporting.lock().await;
    let db = &state.db;
    let pending = db.plays_pending_export(EXPORT_TARGET).await?;
    if pending.is_empty() {
        return Ok(0);
    }
    let pool = nrs_pool::get(state, false).await?;
    let ids: Vec<i64> = pending
        .iter()
        .map(|p| p.entry_id)
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let (identity, editions) = db.display_projections_around(&ids).await?;
    let mut by_target: BTreeMap<i64, Vec<&musiclib_rs::musicdb::PendingExport>> = BTreeMap::new();
    for play in &pending {
        let canonical = identity
            .component_of(play.entry_id)
            .unwrap_or(play.entry_id);
        by_target
            .entry(editions.rank_target(canonical))
            .or_default()
            .push(play);
    }
    let mut exported_to = 0;
    for (target, plays) in by_target {
        let Some(nrs_id) = bound_nrs_id(state, &pool, &identity_members(&identity, target)) else {
            continue;
        };
        let seconds: f64 = plays
            .iter()
            .map(|p| p.listened_seconds - p.exported_seconds)
            .sum();
        if let Err(e) = add_consumed_minutes(state, &nrs_id, seconds / 60.0).await {
            warn!("adding listening time to NRS entry {nrs_id}: {e:#}");
            continue;
        }
        let marks: Vec<(i64, f64)> = plays
            .iter()
            .map(|p| (p.play_id, p.listened_seconds))
            .collect();
        db.record_play_exports(EXPORT_TARGET, &marks).await?;
        exported_to += 1;
    }
    Ok(exported_to)
}

/// Adds `minutes` to the entry's consumed impact: its existing one edited
/// (a track has one consumed slot, and consumed time isn't additive across
/// impacts), else a new one.
async fn add_consumed_minutes(state: &AppState, nrs_id: &str, minutes: f64) -> anyhow::Result<()> {
    let detail = nrs_get(state, &entry_path(nrs_id, "")).await?;
    match own_impact(&detail, CONSUMED_KIND) {
        Some(impact) => {
            let total = consumed_minutes(&impact) + minutes;
            set_consumed_minutes(state, nrs_id, &impact, total).await
        }
        None => {
            let mut fields = Map::new();
            fields.insert("kind".into(), CONSUMED_KIND.into());
            fields.insert("duration_minutes".into(), format!("{minutes:.2}").into());
            post_impact(state, nrs_id, &detail, &fields).await
        }
    }
}

/// Sets a consumed impact's duration, keeping its other params.
async fn set_consumed_minutes(
    state: &AppState,
    nrs_id: &str,
    impact: &Value,
    minutes: f64,
) -> anyhow::Result<()> {
    let mut fields = string_fields(&impact["params"]);
    fields.insert("kind".into(), CONSUMED_KIND.into());
    fields.insert("duration_minutes".into(), format!("{minutes:.2}"));
    put_impact(state, nrs_id, impact, &fields).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn impact(id: &str, kind: &str, params: Value) -> Value {
        json!({ "id": id, "kind": kind, "params": params, "shared": null })
    }

    fn relation(id: &str, kind: &str, from: &str, to: &str, other: &str) -> Value {
        json!({
            "id": id,
            "kind": kind,
            "from": from,
            "to": to,
            "other": { "id": other, "title": other },
            "transform": { "type": "scalar", "factor": 0.2 },
        })
    }

    #[test]
    fn cleanup_keeps_into_s_profile_sums_consumed_and_drops_repeated_relations() {
        let old = json!({
            "impacts": [
                impact("m-old", "music", json!({ "music_base": "0.7" })),
                impact("nei", "nei", json!({})),
                impact("c-old", CONSUMED_KIND, json!({ "duration_minutes": "9.23" })),
            ],
            "relations": [relation("r-old", "remix", "old", "ctb", "ctb")],
        });
        let new = json!({
            "impacts": [
                impact("c-new", CONSUMED_KIND, json!({ "duration_minutes": "3.96" })),
                impact("m-new", "music", json!({ "music_base": "0.65" })),
                impact("v-new", "visual", json!({ "base": "0.5" })),
            ],
            "relations": [
                relation("r-new", "remix", "new", "ctb", "ctb"),
                relation("r-other", "contains", "album", "new", "album"),
                relation("r-between", "remix", "new", "old", "old"),
            ],
        });
        let cleanup = merge_cleanup("new", "old", &new, &old);
        // `old` has its own music, not a visual one: only the music goes.
        let dropped: Vec<&str> = cleanup
            .drop_impacts
            .iter()
            .map(|i| i["id"].as_str().unwrap())
            .collect();
        assert_eq!(dropped, vec!["m-new"]);
        let consumed = cleanup.consumed.unwrap();
        assert_eq!(consumed.impact["id"], "c-old");
        assert_eq!(consumed.drop, vec!["c-new".to_string()]);
        assert!((consumed.minutes_after - 13.19).abs() < 1e-9);
        // NRS drops the relation between the two itself.
        let dropped: Vec<&str> = cleanup
            .drop_relations
            .iter()
            .map(|r| r["id"].as_str().unwrap())
            .collect();
        assert_eq!(dropped, vec!["r-new"]);
    }

    #[test]
    fn loads_latest_frozen_anchor_version_and_resolves_titles() {
        let dir =
            std::env::temp_dir().join(format!("musiclib-anchors-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let db_path = dir.join("state.sqlite");
        let _ = std::fs::remove_file(&db_path);

        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE item (impact TEXT PRIMARY KEY, data TEXT NOT NULL);
                 CREATE TABLE anchor_version (
                     id INTEGER PRIMARY KEY, lane TEXT NOT NULL,
                     created INTEGER NOT NULL, entries TEXT NOT NULL, note TEXT NOT NULL
                 );",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO item (impact, data) VALUES (?1, ?2)",
                ("i1", r#"{"entry":"M-1","title":"Song One"}"#),
            )
            .unwrap();
            conn.execute(
                "INSERT INTO item (impact, data) VALUES (?1, ?2)",
                ("i2", r#"{"entry":"M-2","title":"Song Two"}"#),
            )
            .unwrap();
            // v1 (older, should be ignored in favour of v2)
            conn.execute(
                "INSERT INTO anchor_version (id, lane, created, entries, note) VALUES (1, 'music', 100, ?1, '')",
                [r#"[{"impact":"i1","value":0.3,"confirmed":true,"note":""}]"#],
            )
            .unwrap();
            // v2 (latest, out-of-order + one empty/unconfirmed slot)
            conn.execute(
                "INSERT INTO anchor_version (id, lane, created, entries, note) VALUES (2, 'music', 200, ?1, 'latest')",
                [r#"[
                    {"impact":null,"value":0.05,"confirmed":false,"note":""},
                    {"impact":"i2","value":0.6,"confirmed":true,"note":"chorus"},
                    {"impact":"i1","value":0.2,"confirmed":true,"note":""}
                ]"#],
            )
            .unwrap();
        }

        let lanes = load_anchors_from_db(&db_path).unwrap();
        let _ = std::fs::remove_file(&db_path);

        let music = &lanes["music"];
        assert_eq!(music["version"], 2);
        assert_eq!(music["note"], "latest");
        let entries = music["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0]["value"], 0.2);
        assert_eq!(entries[0]["entry_id"], "M-1");
        assert_eq!(entries[0]["title"], "Song One");
        assert_eq!(entries[1]["value"], 0.6);
        assert_eq!(entries[1]["impact_id"], "i2");
        assert_eq!(entries[1]["title"], "Song Two");
        assert_eq!(entries[1]["note"], "chorus");
    }
}
