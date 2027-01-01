//! The player's shared HTTP surface: the frontend shell, library reads
//! (search, shuffle, entry pages, discographies, tracklists, playable
//! sources), and the user's basic edits (playlists, plays, preferred
//! editions and sources, source privacy, recommendation profiles), plus the
//! playback session. Both servers mount it: the full `server` on the PC and
//! `edge`, the always-on copy that serves a snapshot (docs/plan-edge-server.md).
//! Everything that needs providers, jobs or NRS stays in `bin/server`.

use std::{
    collections::{HashMap, HashSet},
    sync::OnceLock,
};

use bytes::Bytes;
use hyper::{Method, StatusCode};
use serde::Serialize;
use serde_json::json;

use crate::{
    musicdb::{Error as DbError, MusicDb},
    player::{
        Core,
        entries::{
            component_members, dedupe_by_edition, entry_aliases, entry_credits, entry_summaries,
            entry_summaries_with,
        },
        inherited::version_credits,
        playback, playlists, plays, preferences, privacy, recommend_profiles,
        respond::{self, HyperResponse, parse_query},
    },
    providers::backends::soundcloud,
};

/// Routes every request the shared surface answers; `None` for a path it
/// doesn't own, so the server can try its own routes or answer 404.
/// Servers check their own routes first: a path both know (none today) goes
/// to the server's.
pub async fn route(
    core: &Core,
    method: &Method,
    path: &str,
    query: &str,
    body: Bytes,
    on_play: impl FnOnce(plays::Event),
) -> Option<HyperResponse> {
    if recommend_profiles::handles(path) {
        return Some(recommend_profiles::route(core, method, body).await);
    }
    if playlists::handles(path) {
        return Some(playlists::route(core, method, path, body).await);
    }
    if plays::handles(path) {
        return Some(plays::route(core, method, path, query, body, on_play).await);
    }
    let get = *method == Method::GET;
    let post = *method == Method::POST;
    let entry_suffix = |suffix: &str| {
        path.strip_prefix("/api/entries/")
            .and_then(|rest| rest.strip_suffix(suffix))
    };
    let response = match path {
        p if get && p.starts_with("/assets/") => frontend_asset(&p["/assets/".len()..]),
        // PWA: the manifest and the root-scoped service worker.
        "/manifest.webmanifest" if get => frontend_asset("manifest.webmanifest"),
        "/sw.js" if get => frontend_asset("sw.js"),
        "/" | "/search" | "/graph" | "/player" | "/add" | "/import" | "/jobs" | "/settings"
        | "/playlists" | "/share" | "/maybe-same" => {
            if get {
                frontend()
            } else {
                respond::method_not_allowed()
            }
        }
        p if p.starts_with("/entry/")
            || p.starts_with("/graph/")
            || p.starts_with("/playlists/") =>
        {
            if get {
                frontend()
            } else {
                respond::method_not_allowed()
            }
        }
        "/api/library/search" if get => search(core, &parse_query(query)).await,
        "/api/library/shuffle" if get => shuffle_library(core, &parse_query(query)).await,
        "/api/playback" if get => playback::snapshot(core),
        "/api/playback/events" if get => playback::events(core, &parse_query(query)),
        "/api/playback/command" if post => playback::command(core, &body).await,
        "/api/playback/report" if post => playback::report(core, &body),
        "/api/preferred-source" if post => preferences::set_source(core, &body).await,
        "/api/source-privacy" if post => privacy::set(core, &body).await,
        "/api/library/search"
        | "/api/library/shuffle"
        | "/api/playback"
        | "/api/playback/events"
        | "/api/playback/command"
        | "/api/playback/report"
        | "/api/preferred-source"
        | "/api/source-privacy" => respond::method_not_allowed(),
        _ if entry_suffix("/preferred-edition").is_some() => {
            if !post {
                return Some(respond::method_not_allowed());
            }
            preferences::set_edition(core, entry_suffix("/preferred-edition")?, &body).await
        }
        _ if entry_suffix("/playable-sources").is_some() && get => {
            playable_sources(core, entry_suffix("/playable-sources")?).await
        }
        _ if entry_suffix("/credits").is_some() && get => {
            credits(core, entry_suffix("/credits")?).await
        }
        _ if entry_suffix("/cover").is_some() && get => {
            match parse_entry_id(entry_suffix("/cover")?) {
                Ok(id) => crate::player::cover::cover(&core.db, id).await,
                Err(resp) => resp,
            }
        }
        _ if entry_suffix("/discography").is_some() && get => {
            discography(core, entry_suffix("/discography")?, None, query).await
        }
        p if get && p.starts_with("/api/entries/") && p.contains("/discography/") => {
            let rest = &p["/api/entries/".len()..];
            let (id, part) = rest.split_once("/discography/").unwrap_or((rest, ""));
            discography(core, id, Some(part), query).await
        }
        _ if entry_suffix("/anime").is_some() && get => anime(core, entry_suffix("/anime")?).await,
        _ if entry_suffix("/appearances").is_some() && get => {
            appearances(core, entry_suffix("/appearances")?).await
        }
        _ if entry_suffix("/relations").is_some() && get => {
            entry_relations(core, entry_suffix("/relations")?).await
        }
        p if get && p.starts_with("/api/releases/") && p.ends_with("/tracks") => {
            release_tracks(core, &p["/api/releases/".len()..p.len() - "/tracks".len()]).await
        }
        // Any other entry path with a slash is some server's own route.
        p if get
            && p.strip_prefix("/api/entries/")
                .is_some_and(|id| !id.is_empty() && !id.contains('/')) =>
        {
            entry_details(core, &p["/api/entries/".len()..]).await
        }
        _ => return None,
    };
    Some(response)
}

/// The player's files (`frontend/index.html`, `js/`, `css/`, `fonts/`,
/// `vendor/`), embedded at compile time. d3 lives in `vendor/` and is
/// served from here rather than a CDN: the page's script stops at its first
/// use when the CDN can't be reached (a resolver that won't resolve it, say),
/// and everything after that point never runs.
static FRONTEND: include_dir::Dir<'_> =
    include_dir::include_dir!("$CARGO_MANIFEST_DIR/src/bin/server/frontend");

const FRONTEND_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/src/bin/server/frontend");

/// Debug builds, and release builds started with `MUSICLIB_LIVE_FRONTEND` set,
/// re-read the frontend files from the source tree on every request, so a
/// frontend edit only needs a browser refresh, not a rebuild. Other builds
/// (and any binary moved away from its checkout) serve the copy embedded at
/// compile time.
fn live_frontend() -> bool {
    static LIVE: OnceLock<bool> = OnceLock::new();
    *LIVE.get_or_init(|| {
        cfg!(debug_assertions) || std::env::var_os("MUSICLIB_LIVE_FRONTEND").is_some()
    })
}

fn content_type(path: &str) -> &'static str {
    match path.rsplit('.').next() {
        Some("html") => "text/html; charset=utf-8",
        Some("js") | Some("mjs") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("woff2") => "font/woff2",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("json") => "application/json",
        Some("webmanifest") => "application/manifest+json",
        _ => "application/octet-stream",
    }
}

/// One frontend file by its path under `frontend/`, or `None`.
fn frontend_file(rel: &str) -> Option<Bytes> {
    // Only plain relative paths: no `..`, no absolute or hidden segments.
    if rel.is_empty()
        || rel
            .split('/')
            .any(|s| s.is_empty() || s == ".." || s.starts_with('.'))
    {
        return None;
    }
    if live_frontend() {
        if let Ok(bytes) = std::fs::read(std::path::Path::new(FRONTEND_DIR).join(rel)) {
            return Some(Bytes::from(bytes));
        }
    }
    FRONTEND
        .get_file(rel)
        .map(|f| Bytes::from_static(f.contents()))
}

/// `GET /assets/<path>`: a file under `frontend/`.
pub fn frontend_asset(rel: &str) -> HyperResponse {
    match frontend_file(rel) {
        Some(body) => hyper::Response::builder()
            .status(StatusCode::OK)
            .header("Content-Type", content_type(rel))
            // Vendored files carry their version in the path.
            .header(
                "Cache-Control",
                if rel.starts_with("vendor/") {
                    "public, max-age=31536000, immutable"
                } else {
                    "no-cache"
                },
            )
            .body(respond::full(body))
            .expect("response builder"),
        None => respond::not_found(),
    }
}

pub fn frontend() -> HyperResponse {
    frontend_asset("index.html")
}

/// `(embed_url, capabilities)` for a source this player can actually mount an
/// iframe for. `identifier` here is musiclib-rs's canonical form, which is a
/// full URL, not a bare provider id (e.g. `https://youtu.be/{id}` for a
/// video — see `providers::backends::youtube_api::canonicalize::video_url`,
/// `spotify::canonicalize::track_url`) — the `strip_prefix`/`match_track_url`
/// calls below both extract the id and filter to just the playable
/// (video/track) shape, since the same source key also canonicalizes
/// playlists/channels/albums to other URL shapes that aren't directly
/// embeddable here.
///
/// SoundCloud and NicoNico (see docs/plan-video-player.md §"Provider adapter
/// boundary", Phase 3) don't embed from a bare id like YouTube/Spotify do —
/// the frontend drives each through its own JS widget API (`w.soundcloud.com
/// /player/api.js`'s `Widget`, NicoNico's `postMessage`-based `jsapi=1`
/// protocol — see `Player.mountSoundcloud`/`mountNicovideo` in
/// `frontend/index.html`) rather than the plain IFrame Player API YouTube
/// uses, but the embed URL shape is still just a static transform of the
/// canonical identifier, computed here the same as the other two.
pub fn embed_for(source: &str, identifier: &str) -> Option<(String, &'static [&'static str])> {
    match source {
        "youtube" => {
            let id = identifier.strip_prefix("https://youtu.be/")?;
            Some((
                format!("https://www.youtube.com/embed/{id}"),
                &["play", "pause", "seek", "ended_event"][..],
            ))
        }
        "spotify" => {
            let id = identifier.strip_prefix("https://open.spotify.com/track/")?;
            Some((
                format!("https://open.spotify.com/embed/track/{id}"),
                &["play", "pause"][..],
            ))
        }
        "soundcloud" => {
            // Only the track shape is playable — `identifier` may also be a
            // canonical playlist (`.../sets/...`) or artist URL, both of
            // which share the same `soundcloud.com/...` prefix.
            soundcloud::match_track_url(identifier)?;
            Some((
                format!(
                    "https://w.soundcloud.com/player/?url={}",
                    urlencoding::encode(identifier)
                ),
                &["play", "pause", "seek", "ended_event"][..],
            ))
        }
        "nicovideo" => {
            let id = identifier.strip_prefix("https://www.nicovideo.jp/watch/")?;
            Some((
                format!("https://embed.nicovideo.jp/watch/{id}?jsapi=1"),
                &["play", "pause", "seek", "ended_event"][..],
            ))
        }
        _ => None,
    }
}

/// Where a track (or one of its editions) stands for playback, judged from
/// its sources. `Playable` has a source `embed_for` can mount. `Unlinked`
/// has none yet, but the recording may be on a platform musiclib hasn't
/// imported a link from, so it's worth looking for. `Unavailable` exists
/// only as a local file (a `local` source, e.g. a CTB Girls' Dormitory
/// setlist rip), so there's nothing to look for and nothing to play.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Playability {
    Playable,
    Unlinked,
    Unavailable,
}

impl Playability {
    pub fn of<'a>(sources: impl IntoIterator<Item = (&'a str, &'a str)>) -> Self {
        let mut local = false;
        for (source, identifier) in sources {
            if embed_for(source, identifier).is_some() {
                return Self::Playable;
            }
            local |= source == "local";
        }
        if local {
            Self::Unavailable
        } else {
            Self::Unlinked
        }
    }
}

pub async fn search(state: &Core, query: &HashMap<String, String>) -> HyperResponse {
    let q = query.get("q").cloned().unwrap_or_default();
    let limit = query
        .get("limit")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(20)
        .min(100);

    // `type=artist` keeps the limit for the kind a picker can use.
    let kind = query.get("type").map(String::as_str);
    let raw_ids = match state
        .db
        .search_entry_ids_by_alias_of_type(&q, kind, limit)
        .await
    {
        Ok(ids) => ids,
        Err(e) => {
            return respond::error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                &e.to_string(),
            );
        }
    };
    // Fold soft-linked matches, and edition-linked ones (a track and its
    // instrumental), together so the same song doesn't show up as
    // separate-looking rows.
    let rows = match dedupe_by_edition(&state.db, &raw_ids).await {
        Ok(rows) => rows,
        Err(e) => {
            return respond::error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                &e.to_string(),
            );
        }
    };
    let ids: Vec<i64> = rows.iter().map(|r| r.entry_id).collect();
    let summaries = match entry_summaries(&state.db, &ids).await {
        Ok(s) => s,
        Err(e) => {
            return respond::error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                &e.to_string(),
            );
        }
    };
    // `matched_edition`: the edition whose name matched, when it isn't the
    // row's default edition — the player shows it under the row's title.
    let results: Vec<_> = rows
        .iter()
        .filter_map(|r| {
            let mut v = serde_json::to_value(summaries.get(&r.entry_id)?).ok()?;
            v["matched_edition"] = json!(r.matched_edition);
            Some(v)
        })
        .collect();
    respond::json(StatusCode::OK, json!({ "results": results }))
}

/// `GET /api/library/shuffle?limit=N` (default/cap: 100/500) — a uniformly
/// random, playable sample of the library's rows (one per edition group,
/// as search and the library list show them). There's no playlist concept
/// yet, so this is the closest equivalent to "shuffle play" over everything
/// you've catalogued.
///
/// Rejection sampling, so nothing here scales with the library: draw random
/// track ids, resolve just their edition groups (`display_projections_around`),
/// and keep a draw with probability `1 / group size` — otherwise a group
/// with many editions/soft duplicates would be picked proportionally more
/// often. Unplayable groups (same soft-identity + `embed_for` check
/// `release_tracks` uses) are rejected too, and rounds repeat until `limit`
/// rows are found or `MAX_ROUNDS` runs out on a mostly-unplayable library.
///
/// `exclude=track,album,artist` (any subset) skips rows the last-built NRS
/// pool (`nrs_pool`) reaches that way, so the shuffle mix's "new" share
/// doesn't redraw familiar tracks. No pool built yet means nothing excluded.
/// `skip=1,2,3` skips those entry ids (rows already queued).
pub async fn shuffle_library(state: &Core, query: &HashMap<String, String>) -> HyperResponse {
    const MAX_ROUNDS: usize = 8;
    let limit = query
        .get("limit")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(100)
        .clamp(1, 500);
    let mut excluded = state.familiar_excluded(query.get("exclude").map(String::as_str));
    excluded.extend(
        query
            .get("skip")
            .into_iter()
            .flat_map(|s| s.split(','))
            .filter_map(|id| id.parse::<i64>().ok()),
    );

    // Every round pays for the edition groups its draws land in (one huge
    // group gets hit almost every round), so size each round from the
    // yield (kept rows per draw) seen so far, padded, to finish in ~1 round.
    const INITIAL_YIELD: f64 = 0.08;
    const MAX_DRAWS: usize = 10_000;

    let mut seen_groups = HashSet::new();
    let mut tracks = Vec::with_capacity(limit);
    let (mut drawn, mut kept) = (0usize, 0usize);
    for _ in 0..MAX_ROUNDS {
        if tracks.len() >= limit {
            break;
        }
        let rate = if drawn == 0 {
            INITIAL_YIELD
        } else {
            (kept as f64 / drawn as f64).max(0.01)
        };
        let draws = (((limit - tracks.len()) as f64 / rate * 1.5) as usize).clamp(32, MAX_DRAWS);
        match shuffle_round(state, draws, &mut seen_groups, &excluded).await {
            Ok(round) => {
                drawn += draws;
                kept += round.len();
                tracks.extend(round);
            }
            Err(e) => {
                return respond::error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal",
                    &e.to_string(),
                );
            }
        }
    }
    tracks.truncate(limit);
    respond::json(StatusCode::OK, json!({ "tracks": tracks }))
}

/// One `shuffle_library` round over `draws` random ids: the accepted,
/// playable rows, in draw order. `seen_groups` (edition-group roots) carries
/// across rounds so a group is never returned twice; `excluded` default
/// editions are never returned.
async fn shuffle_round(
    state: &Core,
    draws: usize,
    seen_groups: &mut HashSet<i64>,
    excluded: &HashSet<i64>,
) -> anyhow::Result<Vec<serde_json::Value>> {
    let candidates = state.db.sample_track_entry_ids(draws).await?;
    let (identity, editions) = state.db.display_projections_around(&candidates).await?;
    let mut accepted = Vec::new();
    for id in candidates {
        let canonical = identity.component_of(id).unwrap_or(id);
        let group_size: usize = editions
            .members_of(canonical)
            .iter()
            .map(|c| identity.members_by_component.get(c).map_or(1, Vec::len))
            .sum();
        if fastrand::usize(..group_size) != 0 {
            continue;
        }
        let default = editions.default_member_of(canonical);
        if !excluded.contains(&default) && seen_groups.insert(editions.group_of(canonical)) {
            accepted.push(default);
        }
    }
    let summaries = entry_summaries_with(&state.db, &accepted, &identity, &editions).await?;
    Ok(accepted
        .iter()
        .filter_map(|id| {
            let summary = summaries.get(id)?;
            let playable = summary
                .sources
                .iter()
                .any(|s| embed_for(&s.source, &s.identifier).is_some());
            playable.then(|| json!({ "entry_id": id, "title": summary.title }))
        })
        .collect())
}

pub async fn entry_details(state: &Core, id: &str) -> HyperResponse {
    let Ok(entry_id) = id.parse::<i64>() else {
        return respond::error(
            StatusCode::BAD_REQUEST,
            "invalid_input",
            "id must be numeric",
        );
    };
    let summaries = match entry_summaries(&state.db, &[entry_id]).await {
        Ok(s) => s,
        Err(e) => {
            return respond::error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                &e.to_string(),
            );
        }
    };
    let Some(summary) = summaries.get(&entry_id) else {
        return respond::not_found();
    };
    let mut summary = summary.clone();
    if summary.editions.len() > 1 {
        let ids: Vec<i64> = summary.editions.iter().map(|ed| ed.entry_id).collect();
        // Missing artist lines just leave the editions unlabelled — never
        // worth failing the whole entry page over.
        match crate::player::playback::artist_lines(&state.db, &ids).await {
            Ok(mut lines) => {
                for ed in &mut summary.editions {
                    let artists = lines.remove(&ed.entry_id).unwrap_or_default();
                    ed.artist_credit = (!artists.is_empty())
                        .then(|| crate::player::playback::credit_line(&artists));
                    ed.artists = artists.into_iter().map(|a| a.name).collect();
                }
            }
            Err(e) => tracing::warn!("couldn't read artist lines of {entry_id}'s editions: {e:#}"),
        }
        match crate::player::preferences::edition_weights(&state.db, &ids).await {
            Ok(weights) => {
                for ed in &mut summary.editions {
                    ed.preferred_weight = weights.get(&ed.entry_id).copied().unwrap_or(0);
                }
            }
            Err(e) => tracing::warn!("couldn't read preferred editions of {entry_id}: {e:#}"),
        }
    }
    let aliases = match entry_aliases(&state.db, entry_id).await {
        Ok(a) => a,
        Err(e) => {
            return respond::error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                &e.to_string(),
            );
        }
    };
    let pairs: Vec<(String, String)> = summary
        .sources
        .iter()
        .map(|s| (s.source.clone(), s.identifier.clone()))
        .collect();
    let privacy = crate::player::privacy::for_entry(&state.db, &pairs).await;
    let mut body = json!(summary);
    body["aliases"] = json!(aliases);
    body["privacy"] = privacy;
    body["root_sources"] = json!(crate::player::entries::root_sources(&summary));
    respond::json(StatusCode::OK, body)
}

/// `GET /api/entries/{id}/discography` — an artist page's counts and first
/// rows; `/discography/releases`, `/tracks` and `/shuffle` (`part`) — the
/// rest, on demand (see `discography`).
pub async fn discography(state: &Core, id: &str, part: Option<&str>, query: &str) -> HyperResponse {
    let entry_id = match parse_entry_id(id) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let params = parse_query(query);
    let param = |k: &str| params.get(k).map(String::as_str).unwrap_or("");
    let number = |k: &str, default: usize| {
        params
            .get(k)
            .and_then(|v| v.parse().ok())
            .unwrap_or(default)
    };
    let filter = params.get("filter").map_or("all", String::as_str);
    let (offset, limit) = (number("offset", 0), number("limit", usize::MAX));
    let db = &state.db;
    let result = match part {
        None => crate::player::discography::summary(db, entry_id)
            .await
            .map(|s| Some(json!(s))),
        Some("releases") => {
            crate::player::discography::releases(db, entry_id, filter, offset, limit)
                .await
                .map(|p| p.map(|p| json!(p)))
        }
        Some("tracks") => {
            crate::player::discography::tracks(db, entry_id, filter, param("q"), offset, limit)
                .await
                .map(|p| p.map(|p| json!(p)))
        }
        Some("shuffle") => crate::player::discography::shuffle(db, entry_id)
            .await
            .map(|t| Some(json!({ "tracks": t }))),
        Some(_) => return respond::not_found(),
    };
    match result {
        Ok(Some(body)) => respond::json(StatusCode::OK, body),
        Ok(None) => respond::error(StatusCode::BAD_REQUEST, "bad_request", "unknown filter"),
        Err(e) => respond::error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            &e.to_string(),
        ),
    }
}

/// `GET /api/entries/{id}/anime` — the anime a track opens, ends or plays in
/// (`entries::entry_anime`, `docs/ANISONGDB.md`).
pub async fn anime(state: &Core, id: &str) -> HyperResponse {
    let entry_id = match parse_entry_id(id) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    match crate::player::entries::entry_anime(&state.db, entry_id).await {
        Ok(anime) => respond::json(StatusCode::OK, json!({ "anime": anime })),
        Err(e) => respond::error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            &e.to_string(),
        ),
    }
}

/// `GET /api/entries/{id}/appearances` — the releases listing a track,
/// with its position on each (`discography::appearances`).
pub async fn appearances(state: &Core, id: &str) -> HyperResponse {
    let entry_id = match parse_entry_id(id) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    match crate::player::discography::appearances(&state.db, entry_id).await {
        Ok(a) => respond::json_typed(StatusCode::OK, &a),
        Err(e) => respond::error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            &e.to_string(),
        ),
    }
}

/// `GET /api/entries/{id}/credits` — the main artists the entry credits
/// (`entries::entry_credits`), the formatted byline, and all non-main role
/// credits: the entry's own, and apart from them those it has from the song
/// it is a version of (`inherited::version_credits`).
pub async fn credits(state: &Core, id: &str) -> HyperResponse {
    let entry_id = match parse_entry_id(id) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    match credits_json(&state.db, entry_id).await {
        Ok(credits) => respond::json(StatusCode::OK, credits),
        Err(e) => respond::error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            &e.to_string(),
        ),
    }
}

/// The body of `credits`.
pub async fn credits_json(db: &MusicDb, entry_id: i64) -> anyhow::Result<serde_json::Value> {
    let (credits, artist_credit, version) = tokio::try_join!(
        entry_credits(db, entry_id),
        crate::player::playback::artist_line(db, entry_id, None),
        version_credits(db, entry_id),
    )?;
    Ok(json!({
        "credits": credits,
        "artist_credit": artist_credit,
        "roles": version.roles,
        "inherited": version.inherited,
    }))
}

pub fn parse_entry_id(id: &str) -> Result<i64, HyperResponse> {
    id.parse::<i64>().map_err(|_| {
        respond::error(
            StatusCode::BAD_REQUEST,
            "invalid_input",
            "id must be numeric",
        )
    })
}

/// The relations graph around `id`'s edition group: every relation row
/// (enabled or not) touching an edition or a soft-identity member, and the
/// rows between the entries those reach (`MusicDb::relation_graph_around`),
/// plus a display node — own sources only, not the component-wide union —
/// for every entry any of those edges references. A disabled edge still
/// needs its far endpoint rendered as a node even though that entry dropped
/// out of the *live* component, or a plain "Unlink" would make the
/// downgraded edge (and the undo it's supposed to offer) vanish outright.
/// Each node carries its edition role (`edition_group`, `edition_size`,
/// `default_edition`, `folds_into` — see `EditionProjection`). Child
/// (`entry_child`) edges are left out: an artist or release can have
/// thousands, and the discography/release views already list them.
pub async fn entry_relations(state: &Core, id: &str) -> HyperResponse {
    let entry_id = match parse_entry_id(id) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let edges = match state.db.relation_graph_around(entry_id).await {
        Ok(e) => e,
        Err(e) => {
            return respond::error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                &e.to_string(),
            );
        }
    };
    let mut node_ids: Vec<i64> = vec![entry_id];
    for r in &edges {
        node_ids.push(r.entry_a);
        node_ids.push(r.entry_b);
    }
    node_ids.sort_unstable();
    node_ids.dedup();
    let (identity, editions) = match state.db.display_projections_around(&node_ids).await {
        Ok(v) => v,
        Err(e) => return db_error_response(e),
    };
    let summaries = match crate::player::entries::entry_summaries_without_editions(
        &state.db, &node_ids, &identity, &editions,
    )
    .await
    {
        Ok(s) => s,
        Err(e) => {
            return respond::error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                &e.to_string(),
            );
        }
    };
    // Each graph node shows its own credits so an incorrect link cannot
    // obscure the differences the graph is used to inspect.
    let track_ids: Vec<i64> = node_ids
        .iter()
        .copied()
        .filter(|nid| summaries.get(nid).is_some_and(|s| s.entry_type == "track"))
        .collect();
    // Unlabelled versions are better than no graph.
    let artists: HashMap<i64, Vec<String>> =
        match playback::own_artist_lines(&state.db, &track_ids).await {
            Ok(lines) => lines
                .into_iter()
                .map(|(id, line)| (id, line.into_iter().map(|a| a.name).collect()))
                .collect(),
            Err(e) => {
                tracing::warn!("couldn't read artist lines around {entry_id}: {e:#}");
                HashMap::new()
            }
        };
    let mut durations: HashMap<i64, i64> = HashMap::new();
    match state.db.source_rows_by_entry_ids(&node_ids).await {
        Ok(rows) => {
            for row in rows {
                if let Some(&ms) = row.duration_ms.first() {
                    durations.entry(row.entry_id).or_insert(ms);
                }
            }
        }
        Err(e) => return db_error_response(e),
    }
    let nodes: Vec<_> = node_ids
        .iter()
        .map(|&nid| {
            let summary = summaries.get(&nid);
            let own_member = summary.and_then(|s| s.members.iter().find(|m| m.entry_id == nid));
            let canonical = identity.component_of(nid).unwrap_or(nid);
            let rank_target = editions.rank_target(canonical);
            // No relation names the original (a song with one recording,
            // or versions nobody gave a direction): show its default
            // recording as the original. `original_of` itself stays `None`
            // there, for soft-matching and song edits.
            let original = editions
                .original_of(canonical)
                .unwrap_or_else(|| editions.default_member_of(canonical));
            let parent = editions.parent_of(canonical);
            // What this version is, relative to what it was made from.
            let song_kind = parent
                .or(Some(original))
                .filter(|&to| to != canonical)
                .and_then(|to| editions.edge_label(canonical, to))
                .map(|(kind, transformation)| json!({ "kind": kind, "transformation": transformation }));
            json!({
                "entry_id": nid,
                // This node's own title, not the soft-dedup-merged
                // `summary.title` — two soft-linked entries (e.g. a track
                // and its instrumental) can have genuinely different
                // titles, and the graph needs to tell them apart.
                "title": own_member.and_then(|m| m.title.clone()),
                "entry_type": summary.map(|s| s.entry_type.clone()),
                "sources": own_member.map(|m| m.sources.clone()).unwrap_or_default(),
                "edition_group": editions.group_of(canonical),
                "edition_size": editions.members_of(canonical).len(),
                "default_edition": editions.default_member_of(canonical) == canonical,
                "folds_into": (rank_target != canonical).then_some(rank_target),
                "identity": canonical,
                "identity_size": identity
                    .members_by_component
                    .get(&canonical)
                    .map_or(1, Vec::len),
                "artists": artists.get(&nid).cloned().unwrap_or_default(),
                "release_date": summary.and_then(|s| s.release_date.clone()),
                "duration_ms": durations.get(&nid),
                "song_original": original,
                "song_parent": parent,
                "song_kind": song_kind,
            })
        })
        .collect();
    let edges: Vec<_> = edges
        .iter()
        .map(|r| {
            // `extra` holds the reason text and, for dedup-v2 primitive-relation
            // kinds, the `relate(...)` script's metadata map (`transformation`,
            // `derived_side`, …) — parse it so the frontend can render fields
            // directly instead of a raw JSON string. Malformed/absent payloads
            // just render as no metadata, never an error.
            let extra = r
                .extra
                .as_deref()
                .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok());
            json!({
                "entry_a": r.entry_a,
                "entry_b": r.entry_b,
                "kind": r.kind,
                "origin": r.origin,
                "confidence": r.confidence,
                "enabled": r.enabled,
                "extra": extra,
            })
        })
        .collect();
    respond::json(
        StatusCode::OK,
        json!({
            "entry_id": entry_id,
            "nodes": nodes,
            "edges": edges,
        }),
    )
}

pub fn db_error_response(e: DbError) -> HyperResponse {
    match e {
        DbError::InvalidInput(msg) => {
            respond::error(StatusCode::BAD_REQUEST, "invalid_input", &msg)
        }
        DbError::Blocked(msg) => respond::error(StatusCode::CONFLICT, "blocked", &msg),
        DbError::Database(_) => respond::error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            &e.to_string(),
        ),
    }
}

pub async fn playable_sources(state: &Core, id: &str) -> HyperResponse {
    let Ok(entry_id) = id.parse::<i64>() else {
        return respond::error(
            StatusCode::BAD_REQUEST,
            "invalid_input",
            "id must be numeric",
        );
    };
    // Sources are pulled from every soft-linked member of this entry's
    // component, not just its own row — a track only playable via a
    // soft-linked sibling's Spotify source should still be playable here.
    let members = match component_members(&state.db, entry_id).await {
        Ok(m) => m,
        Err(e) => {
            return respond::error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                &e.to_string(),
            );
        }
    };
    let source_rows = match state.db.source_rows_by_entry_ids(&members).await {
        Ok(rows) => rows,
        Err(e) => {
            return respond::error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                &e.to_string(),
            );
        }
    };
    let pairs: Vec<(String, String)> = source_rows
        .iter()
        .map(|s| (s.source.clone(), s.identifier.clone()))
        .collect();
    // The weights only label the switcher; playing doesn't need them here.
    let weights = state
        .db
        .preferred_source_weights(&pairs)
        .await
        .unwrap_or_else(|e| {
            tracing::warn!("couldn't read preferred sources of {entry_id}: {e:#}");
            HashMap::new()
        });
    let sources: Vec<_> = source_rows
        .iter()
        .zip(&pairs)
        .filter_map(|(s, pair)| {
            let (embed_url, capabilities) = embed_for(&s.source, &s.identifier)?;
            Some(json!({
                "provider": s.source,
                "identifier": s.identifier,
                "embed_url": embed_url,
                "capabilities": capabilities,
                // The shortest known: the edge stream has no length of its own.
                "duration_ms": s.duration_ms.first(),
                "preferred_weight": weights.get(pair).copied().unwrap_or(0),
            }))
        })
        .collect();
    respond::json(
        StatusCode::OK,
        json!({ "entry_id": entry_id, "sources": sources }),
    )
}

/// `(disc_no, track_no, track entry)`.
pub type TrackPos = (Option<i32>, Option<i32>, i64);

/// A `TrackPos` for each track `entry_id` lists, in
/// order. Only `track` children count: a release group's children are its
/// releases (and, from some providers, its artist), so a release group with
/// no tracks of its own shows the longest tracklist among its releases.
pub async fn tracklist(db: &MusicDb, entry_id: i64) -> anyhow::Result<Vec<TrackPos>> {
    let (mut tracks, releases) = direct_children(db, entry_id).await?;
    if tracks.is_empty() {
        for release in releases {
            let (release_tracks, _) = direct_children(db, release).await?;
            if release_tracks.len() > tracks.len() {
                tracks = release_tracks;
            }
        }
    }
    // One provider can list two entries soft dedup has since linked: keep
    // one per soft-identity component.
    let ids: Vec<i64> = tracks.iter().map(|(_, _, id)| *id).collect();
    let (identity, _) = db.display_projections_around(&ids).await?;
    let mut seen = HashSet::new();
    tracks.retain(|(_, _, id)| seen.insert(identity.component_of(*id).unwrap_or(*id)));
    Ok(tracks)
}

/// `entry_id`'s track children (ordered as in `tracklist`) and its release
/// children.
async fn direct_children(db: &MusicDb, entry_id: i64) -> anyhow::Result<(Vec<TrackPos>, Vec<i64>)> {
    let pairs = db.pairs_by_entry_ids(&[entry_id]).await?;
    let children = db.child_rows_for_parent_pairs(&pairs).await?;
    let child_pairs: Vec<(String, String)> = children
        .iter()
        .map(|c| (c.child_source.clone(), c.child_identifier.clone()))
        .collect();
    let pair_to_entry: HashMap<(String, String), i64> = db
        .source_rows_for_pairs(&child_pairs)
        .await?
        .into_iter()
        .map(|s| ((s.source, s.identifier), s.entry_id))
        .collect();
    let child_ids: Vec<i64> = pair_to_entry.values().copied().collect();
    let type_of: HashMap<i64, String> = db
        .entry_rows_by_ids(&child_ids)
        .await?
        .into_iter()
        .map(|e| (e.id, e.entry_type))
        .collect();
    let is = |id: &i64, t: &str| type_of.get(id).is_some_and(|et| et == t);

    // Each of the entry's pairs is one provider's tracklist, listing that
    // provider's own track entries — which dedup may not have linked to the
    // other providers'. Show one provider's list, not their union: the
    // longest, preferring one that numbers its tracks.
    let mut by_pair: HashMap<(&str, &str), Vec<TrackPos>> = HashMap::new();
    for c in &children {
        let key = (c.child_source.clone(), c.child_identifier.clone());
        if let Some(&eid) = pair_to_entry.get(&key).filter(|id| is(id, "track")) {
            by_pair
                .entry((c.parent_source.as_str(), c.parent_identifier.as_str()))
                .or_default()
                .push((c.disc_no, c.track_no, eid));
        }
    }
    let mut tracks = by_pair
        .into_iter()
        .max_by_key(|(pair, list)| {
            let numbered = list.iter().all(|(_, track, _)| track.is_some());
            (list.len(), numbered, std::cmp::Reverse(*pair))
        })
        .map(|(_, list)| list)
        .unwrap_or_default();
    tracks.sort_by_key(|(disc, track, _)| (disc.unwrap_or(0), track.unwrap_or(i32::MAX)));
    let mut releases: Vec<i64> = child_ids
        .into_iter()
        .filter(|id| is(id, "release"))
        .collect();
    releases.sort_unstable();
    releases.dedup();
    Ok((tracks, releases))
}

pub async fn release_tracks(state: &Core, id: &str) -> HyperResponse {
    let Ok(entry_id) = id.parse::<i64>() else {
        return respond::error(
            StatusCode::BAD_REQUEST,
            "invalid_input",
            "id must be numeric",
        );
    };
    let ordered = match tracklist(&state.db, entry_id).await {
        Ok(t) => t,
        Err(e) => {
            return respond::error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                &e.to_string(),
            );
        }
    };

    let ids: Vec<i64> = ordered.iter().map(|(_, _, id)| *id).collect();
    let summaries = match entry_summaries(&state.db, &ids).await {
        Ok(s) => s,
        Err(e) => {
            return respond::error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                &e.to_string(),
            );
        }
    };

    // Whether a track is embeddable via any of its own sources *or* a
    // soft-linked sibling's, so the client can skip/dim entries a playlist
    // queue could never actually play instead of discovering that one at a
    // time via a playable-sources round trip each. `summaries` above already
    // did the soft-identity resolution for titles; reuse its `sources` here
    // too rather than resolving components a second time.
    let mut playable_by_entry: HashMap<i64, bool> = HashMap::new();
    for &eid in &ids {
        let Some(summary) = summaries.get(&eid) else {
            continue;
        };
        let playable = summary
            .sources
            .iter()
            .any(|s| embed_for(&s.source, &s.identifier).is_some());
        playable_by_entry.insert(eid, playable);
    }

    // Rows of name-only songs offer "Get full info"; without the answer
    // they just don't.
    let stubs = crate::pipeline::promote::name_only(&state.db, &ids)
        .await
        .unwrap_or_else(|e| {
            tracing::warn!("couldn't tell which tracks are name-only: {e:#}");
            Default::default()
        });
    let tracks: Vec<_> = ordered
        .iter()
        .map(|(disc, track, eid)| {
            let title = summaries.get(eid).and_then(|s| s.title.clone());
            json!({
                "entry_id": eid,
                "disc_no": disc,
                "track_no": track,
                "title": title,
                "playable": playable_by_entry.get(eid).copied().unwrap_or(false),
                "stub": stubs.contains(eid),
            })
        })
        .collect();
    respond::json(
        StatusCode::OK,
        json!({ "entry_id": entry_id, "tracks": tracks }),
    )
}

#[cfg(test)]
mod tests {
    use super::{Playability, embed_for};

    #[test]
    fn playability_prefers_any_embeddable_source() {
        let local = ("local", "local://ctbgd/track/x");
        let video = ("youtube", "https://youtu.be/dQw4w9WgXcQ");
        let mb = ("musicbrainz", "https://musicbrainz.org/recording/x");
        assert_eq!(Playability::of([local, video]), Playability::Playable);
        assert_eq!(Playability::of([mb, local]), Playability::Unavailable);
        assert_eq!(Playability::of([mb]), Playability::Unlinked);
        assert_eq!(Playability::of([]), Playability::Unlinked);
        // A channel URL isn't a video: still nothing to mount.
        assert_eq!(
            Playability::of([("youtube", "https://www.youtube.com/@x")]),
            Playability::Unlinked
        );
    }

    #[test]
    fn soundcloud_track_embeds() {
        let (url, caps) = embed_for("soundcloud", "https://soundcloud.com/laserimouto/prismatix")
            .expect("track URL should embed");
        assert_eq!(
            url,
            "https://w.soundcloud.com/player/?url=https%3A%2F%2Fsoundcloud.com%2Flaserimouto%2Fprismatix"
        );
        assert_eq!(caps, ["play", "pause", "seek", "ended_event"]);
    }

    #[test]
    fn soundcloud_playlist_and_artist_urls_are_not_embeddable() {
        assert!(
            embed_for(
                "soundcloud",
                "https://soundcloud.com/laserimouto/sets/anime"
            )
            .is_none()
        );
        assert!(embed_for("soundcloud", "https://soundcloud.com/laserimouto").is_none());
    }

    #[test]
    fn nicovideo_watch_url_embeds() {
        let (url, caps) = embed_for("nicovideo", "https://www.nicovideo.jp/watch/sm46158033")
            .expect("watch URL should embed");
        assert_eq!(url, "https://embed.nicovideo.jp/watch/sm46158033?jsapi=1");
        assert_eq!(caps, ["play", "pause", "seek", "ended_event"]);
    }

    #[test]
    fn nicovideo_non_video_urls_are_not_embeddable() {
        assert!(embed_for("nicovideo", "https://www.nicovideo.jp/user/12345").is_none());
        assert!(embed_for("nicovideo", "https://www.nicovideo.jp/mylist/12345").is_none());
    }
}
