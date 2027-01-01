//! The PC server's own player API: library ingest and jobs, curation
//! (relations, songs, display names), and the NRS pool. The shared half
//! (frontend, library reads, the user's basic edits) is
//! `musiclib_rs::player::library`, mounted after this.
//! This is deliberately *not* part of the NRS Store Protocol
//! (`store_protocol.rs`) — it's musiclib-rs's own UI-facing surface, per
//! docs/plan-video-player.md Phase 1. Browsing/playback stays read-only
//! (YouTube and Spotify embeds, no persistence/dedup sidebar) except for the
//! `ingest` job below, which the frontend uses as its "add a song" affordance
//! instead of the `import` CLI. It reuses the exact same
//! `pipeline::ingest::ingest_entries` call and `JobManager` machinery as
//! `store_protocol::ingest` — just under `/api` with a response shape that
//! matches this module's other endpoints (numeric `entry_id`, not NRS's
//! string `store_id`) rather than the store-protocol wire format. The
//! frontend owns queue state entirely client-side; this module just tells it
//! which tracks are playable at all (the `playable` flag on
//! `/releases/:id/tracks`).

use musiclib_rs::player::maybe_same;
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use bytes::Bytes;
use hyper::{Method, StatusCode};
use musiclib_rs::{
    musicdb::{DERIVED_FROM, IdentityJudgment, NewDedupFeedback, RowImage, SongEdit},
    pipeline::{
        dedup::DedupConfig, description_credits, ingest::ingest_entries, promote,
        softmatch::match_changed_entries_offloaded,
    },
    player::library::{db_error_response, entry_details, parse_entry_id},
};
use serde::Deserialize;
use serde_json::json;

use crate::{
    entries::{component_members, entry_summaries},
    fetch_options,
    library::credits,
    respond::{self, HyperResponse, parse_query},
    state::AppState,
};

/// `<config_dir>/fetch_options/` — where the import form's depth presets are
/// read from, fresh on every request (see `fetch_options`'s module doc).
pub(crate) fn fetch_options_dir() -> std::path::PathBuf {
    fetch_options::dir()
}

/// The server's own player routes: ingest and jobs, curation (relations,
/// songs, display names, unmerge), finding sources, and the NRS pool. The
/// rest of the player (`library::route`) is shared with the edge server.
/// `None` for a path this doesn't answer.
pub async fn route(
    state: &Arc<AppState>,
    method: &Method,
    path: &str,
    query: &str,
    body: &Bytes,
) -> Option<HyperResponse> {
    let body = body.clone();
    let post = *method == Method::POST;
    let entry_suffix = |suffix: &str| {
        path.strip_prefix("/api/entries/")
            .and_then(|rest| rest.strip_suffix(suffix))
    };
    let response = match path {
        #[cfg(feature = "nrs")]
        "/api/library/nrs-pool" if *method == Method::GET => {
            nrs_pool_json(state, &parse_query(query)).await
        }
        "/api/capabilities" if *method == Method::GET => respond::json(
            StatusCode::OK,
            json!({ "server": "primary", "ingest": true, "curation": true, "credit_edits": true, "nrs": cfg!(feature = "nrs"), "spotify_stream": crate::edge_relay::RELAY.configured() }),
        ),
        "/api/fetch-options/files" if *method == Method::GET => fetch_options_files(),
        "/api/maybe-same" if *method == Method::GET => {
            maybe_same_list(state, &parse_query(query)).await
        }
        "/api/maybe-same/count" if *method == Method::GET => {
            maybe_same_count(state, &parse_query(query)).await
        }
        "/api/maybe-same/answer" if post => {
            recredit_after(state, maybe_same_answer(state, &body, false).await)
        }
        "/api/maybe-same/undo" if post => {
            recredit_after(state, maybe_same_answer(state, &body, true).await)
        }
        "/api/fetch-options/entry-points" if *method == Method::GET => {
            fetch_options_entry_points(&parse_query(query)).await
        }
        "/api/ingest" if post => ingest(state, &body).await,
        p if p.starts_with("/api/jobs/") => {
            let id = &p["/api/jobs/".len()..];
            match *method {
                Method::GET => job_status(state, id).await,
                Method::DELETE => job_cancel(state, id).await,
                _ => respond::method_not_allowed(),
            }
        }
        "/api/relations/link" if post => recredit_after(state, link_relation(state, &body).await),
        "/api/relations/unlink" if post => {
            recredit_after(state, unlink_relation(state, &body).await)
        }
        "/api/relations/relate" if post => {
            recredit_after(state, relate_entries(state, &body).await)
        }
        "/api/relations/unrelate" if post => {
            recredit_after(state, set_relation_enabled(state, &body, false).await)
        }
        "/api/relations/restore" if post => {
            recredit_after(state, set_relation_enabled(state, &body, true).await)
        }
        "/api/relations/derive" if post => {
            recredit_after(state, derive_edition(state, &body).await)
        }
        "/api/songs/edit" if post => recredit_after(state, edit_song(state, &body).await),
        "/api/relations/rows" if post => {
            recredit_after(state, restore_relation_rows(state, &body).await)
        }
        "/api/fetch-options/files"
        | "/api/fetch-options/entry-points"
        | "/api/capabilities"
        | "/api/maybe-same"
        | "/api/maybe-same/count"
        | "/api/maybe-same/answer"
        | "/api/maybe-same/undo"
        | "/api/ingest"
        | "/api/relations/link"
        | "/api/relations/unlink"
        | "/api/relations/relate"
        | "/api/relations/unrelate"
        | "/api/relations/restore"
        | "/api/relations/derive"
        | "/api/songs/edit"
        | "/api/relations/rows" => respond::method_not_allowed(),
        p if p.starts_with("/api/entries/") && p.contains("/credits/") => {
            let rest = &p["/api/entries/".len()..];
            let parts: Vec<&str> = rest.split('/').collect();
            match (method, parts.as_slice()) {
                (&Method::POST, &[id, "credits", artist, "display-name"]) => {
                    set_credit_display_name(state, id, artist, &body).await
                }
                (&Method::GET, &[id, "credits", "edits"]) => {
                    crate::credit_edit::show(state, id).await
                }
                (&Method::POST, &[id, "credits", action @ ("hide" | "add" | "remove")]) => {
                    crate::credit_edit::edit(state, id, action, &body).await
                }
                (_, &[_, "credits", "edits" | "hide" | "add" | "remove"])
                | (_, &[_, "credits", _, "display-name"]) => respond::method_not_allowed(),
                _ => respond::not_found(),
            }
        }
        _ if entry_suffix("/credits").is_some() && *method != Method::GET => {
            respond::method_not_allowed()
        }
        _ if entry_suffix("/display-name").is_some() => {
            if !post {
                return Some(respond::method_not_allowed());
            }
            set_display_name(state, entry_suffix("/display-name")?, &body).await
        }
        _ if entry_suffix("/find-sources").is_some() => {
            if *method != Method::GET {
                return Some(respond::method_not_allowed());
            }
            match parse_entry_id(entry_suffix("/find-sources")?) {
                Ok(id) => {
                    let q = parse_query(query).remove("q").unwrap_or_default();
                    crate::find_source::search(state, id, &q).await
                }
                Err(resp) => resp,
            }
        }
        _ if entry_suffix("/full-info").is_some() => {
            if !post {
                return Some(respond::method_not_allowed());
            }
            match parse_entry_id(entry_suffix("/full-info")?) {
                Ok(id) => full_info(state, id).await,
                Err(resp) => resp,
            }
        }
        _ if entry_suffix("/attach-source").is_some() => {
            if !post {
                return Some(respond::method_not_allowed());
            }
            match parse_entry_id(entry_suffix("/attach-source")?) {
                Ok(id) => crate::find_source::attach(state, id, &body).await,
                Err(resp) => resp,
            }
        }
        _ if entry_suffix("/identity").is_some() => {
            if *method != Method::GET {
                return Some(respond::method_not_allowed());
            }
            match parse_entry_id(entry_suffix("/identity")?) {
                Ok(id) => crate::unmerge::identity(state, id).await,
                Err(resp) => resp,
            }
        }
        _ if entry_suffix("/split").is_some() => {
            if !post {
                return Some(respond::method_not_allowed());
            }
            match parse_entry_id(entry_suffix("/split")?) {
                Ok(id) => recredit_after(state, crate::unmerge::split(state, id, &body).await),
                Err(resp) => resp,
            }
        }
        p if p.starts_with("/api/barriers/") => {
            if *method != Method::DELETE {
                return Some(respond::method_not_allowed());
            }
            crate::unmerge::remove_barrier(state, &p["/api/barriers/".len()..]).await
        }
        _ => return None,
    };
    Some(response)
}

/// A relation edit can join or split artist identities, changing the name
/// the playing track's artist line uses: once it succeeds, look it up again.
fn recredit_after(state: &Arc<AppState>, response: HyperResponse) -> HyperResponse {
    if response.status().is_success() {
        state.playback.recredit();
    }
    response
}

/// `GET /api/library/nrs-pool[?refresh=1]` — the shuffle mix's familiar
/// pool (see `nrs_pool`): `available: false` with the reason when the NRS
/// app can't be read, so the player falls back to a plain shuffle. Absent
/// (404) in a build without the `nrs` feature, which the player treats the
/// same way.
#[cfg(feature = "nrs")]
async fn nrs_pool_json(state: &Arc<AppState>, query: &HashMap<String, String>) -> HyperResponse {
    let refresh = query.get("refresh").is_some_and(|v| v == "1");
    match crate::nrs_pool::get(state, refresh).await {
        Ok(pool) => respond::json(
            StatusCode::OK,
            json!({ "available": true, "nrs_url": state.nrs_url, "pool": &*pool }),
        ),
        Err(e) => respond::json(
            StatusCode::OK,
            json!({ "available": false, "nrs_url": state.nrs_url, "error": format!("{e:#}") }),
        ),
    }
}

/// The pages of NRS's entries, as `maybe_same::url_key`s. Without NRS its
/// artists only lose their head start.
async fn nrs_artists(state: &AppState) -> HashSet<String> {
    #[cfg(feature = "nrs")]
    let nrs = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        musiclib_rs::pipeline::promote::nrs_urls(&state.nrs_url, false),
    )
    .await
    .ok()
    .and_then(Result::ok)
    .unwrap_or_default();
    #[cfg(not(feature = "nrs"))]
    let nrs: Vec<String> = Vec::new();
    nrs.iter()
        .map(|u| maybe_same::url_key(u).to_owned())
        .collect()
}

/// Finds the order of the "Maybe the same?" list again.
pub async fn refresh_maybe_same_order(state: Arc<AppState>) {
    let nrs = nrs_artists(&state).await;
    if let Err(e) = state.maybe_same.refresh(&state.db, &nrs).await {
        tracing::warn!("ordering the artist suggestions failed: {e:#}");
    }
}

/// `GET /api/maybe-same?offset=&limit=`: the open artist suggestions.
async fn maybe_same_list(state: &Arc<AppState>, query: &HashMap<String, String>) -> HyperResponse {
    let number = |key: &str, default: usize| {
        query
            .get(key)
            .and_then(|v| v.parse().ok())
            .unwrap_or(default)
    };
    let nrs = nrs_artists(state).await;
    match maybe_same::list(
        &state.db,
        &nrs,
        &state.maybe_same,
        query.get("entry").and_then(|v| v.parse().ok()),
        number("offset", 0),
        number("limit", 10).min(50),
    )
    .await
    {
        Ok(listing) => {
            if state.maybe_same.is_old() {
                tokio::task::spawn_local(refresh_maybe_same_order(Arc::clone(state)));
            }
            respond::json(StatusCode::OK, json!(listing))
        }
        Err(e) => respond::error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            &format!("{e:#}"),
        ),
    }
}

/// `GET /api/maybe-same/count?entry=`: how many concern one artist.
async fn maybe_same_count(state: &Arc<AppState>, query: &HashMap<String, String>) -> HyperResponse {
    let Some(entry) = query.get("entry").and_then(|v| v.parse().ok()) else {
        return respond::error(StatusCode::BAD_REQUEST, "invalid_input", "entry required");
    };
    match maybe_same::count_for(&state.db, entry).await {
        Ok(count) => respond::json(StatusCode::OK, json!({ "count": count })),
        Err(e) => respond::error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            &format!("{e:#}"),
        ),
    }
}

/// `POST /api/maybe-same/answer` and `/undo`.
async fn maybe_same_answer(state: &Arc<AppState>, body: &[u8], undo: bool) -> HyperResponse {
    let reply: maybe_same::Reply = match serde_json::from_slice(body) {
        Ok(reply) => reply,
        Err(e) => {
            return respond::error(StatusCode::BAD_REQUEST, "invalid_input", &e.to_string());
        }
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    match maybe_same::answer(&state.db, &reply, undo, now).await {
        Ok(true) => respond::json(StatusCode::OK, json!({ "ok": true })),
        Ok(false) => respond::error(StatusCode::NOT_FOUND, "not_found", "no such suggestion"),
        Err(e) => respond::error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            &format!("{e:#}"),
        ),
    }
}

/// Return the file list and the visible presets, including the built-in quick preset.
fn fetch_options_files() -> HyperResponse {
    let available = fetch_options::list_files(&fetch_options_dir());
    let mut files = vec![
        json!({ "id": fetch_options::SHALLOW_ID, "label": "Quick (1 level deep, no config file)" }),
    ];
    files.extend(available.iter().map(|file| json!({ "id": file.id })));
    let mut presets: Vec<_> = available
        .into_iter()
        .flat_map(|file| file.presets)
        .collect();
    presets.sort_by_cached_key(|preset| {
        (
            preset.label.to_lowercase(),
            preset.file.clone(),
            preset.entry_point.clone(),
        )
    });
    presets.insert(
        0,
        fetch_options::PresetEntry {
            file: fetch_options::SHALLOW_ID.to_owned(),
            entry_point: fetch_options::DEFAULT_ENTRY_POINT.to_owned(),
            label: "Quick (one level deep)".to_owned(),
        },
    );
    respond::json(
        StatusCode::OK,
        json!({ "files": files, "presets": presets }),
    )
}

/// `GET /api/fetch-options/entry-points?file=<id>` — the entry points one
/// picked file offers, i.e. its YAML document's top-level keys (`main` and
/// whatever other named sets it defines — see `fetch_options`'s module doc
/// on why a file can offer more than one). Hidden sets remain addressable.
async fn fetch_options_entry_points(query: &HashMap<String, String>) -> HyperResponse {
    let Some(file_id) = query.get("file") else {
        return respond::error(StatusCode::BAD_REQUEST, "invalid_input", "file is required");
    };
    if file_id == fetch_options::SHALLOW_ID {
        return respond::json(StatusCode::OK, json!({ "entry_points": [] }));
    }
    match fetch_options::entry_points(&fetch_options_dir(), file_id).await {
        Ok(names) => respond::json(StatusCode::OK, json!({ "entry_points": names })),
        Err(message) => respond::error(StatusCode::BAD_REQUEST, "invalid_input", &message),
    }
}

#[derive(Deserialize)]
struct IngestFetchOptions {
    /// A file id from `GET /api/fetch-options/files`.
    file: String,
    /// An entry-point name from `GET /api/fetch-options/entry-points`.
    /// Defaults to `"main"` — see `fetch_options::DEFAULT_ENTRY_POINT`.
    #[serde(default = "default_entry_point")]
    entry_point: String,
}

fn default_entry_point() -> String {
    fetch_options::DEFAULT_ENTRY_POINT.to_string()
}

#[derive(Deserialize)]
struct IngestRequest {
    query: String,
    /// Omitted falls back to the server's process-wide default
    /// (`--fetch-options`, or the built-in 1-level-deep fallback) — same as
    /// before this field existed.
    #[serde(default)]
    fetch_options: Option<IngestFetchOptions>,
    /// Refresh the growing listings the ingest reaches (uploads, playlists,
    /// discographies) instead of serving their snapshots, like `import
    /// --refresh <url>`: see new items now rather than after the next
    /// update. Not counted against the update's budget.
    #[serde(default)]
    refresh: bool,
}

/// `POST /api/ingest` — the webapp's "add a song" affordance: runs
/// `pipeline::ingest::ingest_entries` (the same fetch/flush/dedup sequence the
/// `import` CLI and `store_protocol::ingest` use) as a background job against
/// the shared `AppState`, so it competes for the same `MusicDb` connection
/// and provider HTTP budget as everything else this process is doing — see
/// `job_status` for the write-during-read question this raises for concurrent
/// browsing. Returns `202` with a `job_id`; poll `GET /api/jobs/:id` for
/// progress and the eventual `entry_id`.
async fn ingest(state: &Arc<AppState>, body: &[u8]) -> HyperResponse {
    let req: IngestRequest = match serde_json::from_slice(body) {
        Ok(r) => r,
        Err(e) => return respond::error(StatusCode::BAD_REQUEST, "invalid_input", &e.to_string()),
    };
    let query = req.query.trim().to_string();
    if query.is_empty() {
        return respond::error(
            StatusCode::BAD_REQUEST,
            "invalid_input",
            "query must not be empty",
        );
    }
    let (pool, options_id) = match &req.fetch_options {
        Some(fo) => {
            match fetch_options::resolve(&fetch_options_dir(), &fo.file, &fo.entry_point).await {
                Some(resolved) => resolved,
                None => {
                    return respond::error(
                        StatusCode::BAD_REQUEST,
                        "invalid_input",
                        &format!(
                            "unknown fetch_options file/entry_point {:?}/{:?}",
                            fo.file, fo.entry_point
                        ),
                    );
                }
            }
        }
        None => (Arc::clone(&state.pool), state.root_id),
    };

    let providers = if req.refresh {
        match crate::update::refreshing_providers(state).await {
            Ok(providers) => providers,
            Err(e) => {
                return respond::error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal",
                    &format!("{e:#}"),
                );
            }
        }
    } else {
        Arc::clone(&state.providers)
    };

    let meta = crate::jobs::JobMeta {
        label: format!("Import {query}"),
        trigger: crate::jobs::Trigger::Manual,
        params: json!({
            "query": query,
            "fetch_options": req.fetch_options.as_ref().map(|fo| json!({
                "file": fo.file,
                "entry_point": fo.entry_point,
            })),
            "refresh": req.refresh,
        }),
    };
    let job_id = spawn_ingest_job(
        state,
        vec![query],
        pool,
        options_id,
        providers,
        meta,
        ImportKind::ByHand,
    );

    respond::json(
        StatusCode::ACCEPTED,
        json!({ "job_id": job_id, "op": "ingest", "status": "pending" }),
    )
}

/// Who asked for an import.
pub(crate) enum ImportKind {
    /// The user: the new videos' descriptions are read for credits right
    /// after, instead of in the next nightly update.
    ByHand,
    /// The radio. The job waits for one of the gate's permits before
    /// importing: imports sharing a one-permit gate run one at a time instead
    /// of all competing for the database and memory at once.
    Radio(Arc<tokio::sync::Semaphore>),
}

/// Reads the descriptions of `entries`' new videos for credits, in the
/// background (`description_credits::imported_step`).
fn read_credits_soon(state: &Arc<AppState>, entries: HashSet<i64>) {
    let state = Arc::clone(state);
    crate::offload::detach(async move {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        let added = description_credits::imported_step(&state.db, &state.http, now, entries).await;
        if added > 0 {
            state.playback.recredit();
        }
    });
}

/// Runs `ingest_entries` for `queries` as one `ingest` job; returns its id.
/// Several queries share one run: one traversal (an entity reachable from
/// several is fetched once), one flush, one soft-dedup pass. With one query
/// the job succeeds with `{"entry_id"}`; with several, with `{"entry_ids"}`
/// (per query, null where no provider recognised it). It fails when no
/// provider recognised any query.
pub(crate) fn spawn_ingest_job(
    state: &Arc<AppState>,
    queries: Vec<String>,
    pool: Arc<musiclib_rs::providers::types::EntryFetchOptionsPool>,
    options_id: musiclib_rs::providers::types::OptionsId,
    providers: Arc<Vec<Arc<dyn musiclib_rs::providers::FetchProvider>>>,
    meta: crate::jobs::JobMeta,
    kind: ImportKind,
) -> String {
    let job_state = Arc::clone(state);
    state.jobs.spawn("ingest", meta, move |handle| async move {
        let by_hand = matches!(kind, ImportKind::ByHand);
        let _permit = match kind {
            ImportKind::Radio(gate) => {
                handle.progress("queued", "waiting for earlier imports");
                match gate.acquire_owned().await {
                    Ok(permit) => Some(permit),
                    Err(_) => return handle.fail("internal", "import queue closed"),
                }
            }
            ImportKind::ByHand => None,
        };
        handle.progress("fetching", "running import pipeline");
        let usage = musiclib_rs::http::usage::Usage::new();
        let sink = crate::ingest_progress::JobProgressSink::new(handle.clone(), Arc::clone(&usage));
        let ingest_state = Arc::clone(&job_state);
        let result = crate::offload::run(musiclib_rs::http::usage::scope(usage, async move {
            let job_state = ingest_state;
            ingest_entries(
                &job_state.db,
                &providers,
                &pool,
                options_id,
                job_state.soft_cfg.as_ref(),
                queries,
                Some(sink),
                None,
                false,
            )
            .await
        }))
        .await;
        if result.is_ok() {
            let moved = job_state.playback.repoint_merged(&job_state.db).await;
            if moved > 0 {
                tracing::info!("re-pointed {moved} queued track(s) the import merged");
            }
        }
        if let Ok(outcome) = &result
            && by_hand
        {
            let entries = outcome.touched_ids.iter().copied();
            let entries = entries.chain(outcome.entry_ids.iter().copied().flatten());
            read_credits_soon(&job_state, entries.collect());
        }
        match result {
            Ok(outcome) => match outcome.entry_ids.as_slice() {
                _ if outcome.entry_ids.iter().all(Option::is_none) => {
                    handle.fail("not_found", "no provider recognised the query")
                }
                [Some(id)] => handle.succeed(json!({ "entry_id": id })),
                ids => handle.succeed(json!({ "entry_ids": ids })),
            },
            Err(e) => handle.fail("provider_error", e.to_string()),
        }
    })
}

/// `POST /api/entries/{id}/full-info`: imports a name-only song now
/// (`pipeline::promote`), as pasting its links would, with its Topic video,
/// then soft-dedups. A job whose result is `{"entry_id"}`; `{"full": true}`
/// without a job when the song has full data or nothing to fetch.
async fn full_info(state: &Arc<AppState>, entry_id: i64) -> HyperResponse {
    let candidate = match promote::candidate_for(&state.db, entry_id).await {
        Ok(Some(c)) => c,
        Ok(None) => return respond::json(StatusCode::OK, json!({ "full": true })),
        Err(e) => {
            return respond::error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                &format!("{e:#}"),
            );
        }
    };
    let label = format!(
        "Get full info: {}",
        candidate.title.as_deref().unwrap_or("untitled")
    );
    let meta = crate::jobs::JobMeta {
        label,
        trigger: crate::jobs::Trigger::Manual,
        params: json!({ "entry_id": entry_id }),
    };
    let job_state = Arc::clone(state);
    let job_id = state
        .jobs
        .spawn("full_info", meta, move |handle| async move {
            handle.progress("fetching", "importing the song");
            let usage = musiclib_rs::http::usage::Usage::new();
            let sink =
                crate::ingest_progress::JobProgressSink::new(handle.clone(), Arc::clone(&usage));
            let worker = Arc::clone(&job_state);
            let result = crate::offload::run(musiclib_rs::http::usage::scope(usage, async move {
                let state = worker;
                let selection = promote::Selection {
                    candidates: vec![candidate],
                    eligible: 1,
                    ..Default::default()
                };
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs() as i64);
                let report = promote::promote(
                    promote::PromoteContext {
                        db: &state.db,
                        providers: &state.providers,
                        http: Arc::clone(&state.http),
                        youtube_budget: None,
                        ytmusicapi_url: state.registry.ytmusicapi_url(),
                        fetch_options_dir: fetch_options_dir(),
                        progress: Some(sink.clone()),
                        on_progress: None,
                    },
                    selection,
                    now,
                )
                .await?;
                if let Some(cfg) = state.soft_cfg.as_ref() {
                    let mut cfg = cfg.clone();
                    cfg.progress = Some(sink);
                    match_changed_entries_offloaded(
                        state.db.clone(),
                        DedupConfig::load(&state.db).await?,
                        Arc::clone(&state.providers),
                        cfg,
                    )
                    .await?;
                }
                anyhow::Ok(report)
            }))
            .await;
            match result {
                Ok(report) => {
                    job_state.playback.repoint_merged(&job_state.db).await;
                    job_state.playback.recredit();
                    read_credits_soon(&job_state, report.promoted_ids.iter().copied().collect());
                    match report.promoted_ids.first() {
                        Some(id) => handle.succeed(json!({ "entry_id": id })),
                        None => handle.fail(
                            "not_found",
                            report
                                .notes
                                .first()
                                .cloned()
                                .unwrap_or_else(|| "no source gave full data".to_string()),
                        ),
                    }
                }
                Err(e) => handle.fail("provider_error", format!("{e:#}")),
            }
        });
    respond::json(
        StatusCode::ACCEPTED,
        json!({ "job_id": job_id, "op": "full_info", "status": "pending" }),
    )
}

async fn job_status(state: &Arc<AppState>, id: &str) -> HyperResponse {
    match state.jobs.find(id).await {
        Some(view) => respond::json_typed(StatusCode::OK, &view),
        None => respond::not_found(),
    }
}

async fn job_cancel(state: &Arc<AppState>, id: &str) -> HyperResponse {
    if state.jobs.cancel(id) {
        job_status(state, id).await
    } else {
        respond::not_found()
    }
}

#[derive(Deserialize)]
struct DisplayNameRequest {
    name: Option<String>,
}

/// `POST /api/entries/{id}/display-name` — `{"name": "…"}` shows the entry
/// (its whole soft-identity component) by that name everywhere instead of
/// the one its aliases give it; `{"name": null}` or a blank name goes back
/// to the aliases.
async fn set_display_name(state: &Arc<AppState>, id: &str, body: &[u8]) -> HyperResponse {
    let entry_id = match parse_entry_id(id) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let req: DisplayNameRequest = match serde_json::from_slice(body) {
        Ok(req) => req,
        Err(e) => return respond::error(StatusCode::BAD_REQUEST, "invalid_input", &e.to_string()),
    };
    let name = req.name.as_deref().map(str::trim).filter(|n| !n.is_empty());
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
    if let Err(e) = state.db.set_display_name(entry_id, &members, name).await {
        return db_error_response(e);
    }
    // Queued copies of a track carry its title; the playing track's artist
    // line may use this name.
    if let Ok(summaries) = entry_summaries(&state.db, &[entry_id]).await
        && let Some(title) = summaries.get(&entry_id).and_then(|s| s.title.clone())
    {
        state.playback.retitle(&members, &title);
    }
    state.playback.recredit();
    entry_details(state, id).await
}

/// `POST /api/entries/{id}/credits/{artist}/display-name` — `{"name": "…"}`
/// credits the artist by that name on this entry only; `{"name": null}` or
/// a blank name goes back to the artist's own name. Answers with the
/// entry's credits.
async fn set_credit_display_name(
    state: &Arc<AppState>,
    id: &str,
    artist: &str,
    body: &[u8],
) -> HyperResponse {
    let (entry_id, artist_id) = match (parse_entry_id(id), parse_entry_id(artist)) {
        (Ok(e), Ok(a)) => (e, a),
        (Err(resp), _) | (_, Err(resp)) => return resp,
    };
    let req: DisplayNameRequest = match serde_json::from_slice(body) {
        Ok(req) => req,
        Err(e) => return respond::error(StatusCode::BAD_REQUEST, "invalid_input", &e.to_string()),
    };
    let name = req.name.as_deref().map(str::trim).filter(|n| !n.is_empty());
    let members = match (
        component_members(&state.db, entry_id).await,
        component_members(&state.db, artist_id).await,
    ) {
        (Ok(e), Ok(a)) => (e, a),
        (Err(e), _) | (_, Err(e)) => {
            return respond::error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                &e.to_string(),
            );
        }
    };
    if let Err(e) = state
        .db
        .set_credit_display_name(entry_id, &members.0, artist_id, &members.1, name)
        .await
    {
        return db_error_response(e);
    }
    state.playback.recredit();
    credits(state, id).await
}

#[derive(Deserialize)]
struct RelationRequest {
    a: i64,
    b: i64,
    /// Only meaningful for unlink: take back a link made by mistake without
    /// keeping the two apart (the player's Undo). Ignored by link.
    #[serde(default)]
    retract: bool,
}

fn parse_relation_body(body: &[u8]) -> Result<RelationRequest, HyperResponse> {
    serde_json::from_slice(body)
        .map_err(|e| respond::error(StatusCode::BAD_REQUEST, "invalid_input", &e.to_string()))
}

/// `POST /api/relations/link` — asserts a direct `same_identity` edge
/// between `a` and `b` via `MusicDb::record_identity_feedback`, the same
/// reversible, append-only soft-identity path the automatic dedup pipeline
/// uses, so this is real calibration data (`dedup_feedback`), not a
/// UI-only toggle. `entry_summaries` already unions sources across a
/// component regardless of which member id is requested, and
/// `dedupe_by_edition` already folds search results down to one
/// (default-edition) row per component, so both merge and hide fall out of
/// existing read paths for free — nothing else needs updating here.
async fn link_relation(state: &Arc<AppState>, body: &[u8]) -> HyperResponse {
    let req = match parse_relation_body(body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let feedback = NewDedupFeedback {
        entry_a: req.a,
        entry_b: req.b,
        judgment: IdentityJudgment::Same,
        origin: "manual".to_string(),
        model_version: None,
        probability: None,
        candidate_channels: None,
        features: None,
        evidence: None,
        note: Some("linked from the player UI".to_string()),
        supersedes_id: None,
    };
    if let Err(e) = state.db.record_identity_feedback(feedback).await {
        return db_error_response(e);
    }
    respond::json(StatusCode::OK, json!({ "ok": true }))
}

/// `POST /api/relations/unlink` — keeps `a` and `b` apart for good
/// (`different_identity`): no dedup pass or import joins them again, even
/// through a third entry, until a Link between them (`musicdb::unlinks`).
/// With `retract`, it only disables whatever links exactly `a` and `b`
/// (`Unsure`), as if the link had never been made.
///
/// Operating on the literal edge (rather than "detach this entry from
/// wherever it's attached") is what makes it correct: components form
/// transitively, so the pair a UI shows as "linked" often isn't the pair
/// holding the actual relation row — the graph view always passes the real
/// edge endpoints here, never a guessed one.
async fn unlink_relation(state: &Arc<AppState>, body: &[u8]) -> HyperResponse {
    let req = match parse_relation_body(body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let (judgment, note) = if req.retract {
        (IdentityJudgment::Unsure, "link undone from the player UI")
    } else {
        (IdentityJudgment::Different, "unlinked from the player UI")
    };
    let feedback = NewDedupFeedback {
        entry_a: req.a,
        entry_b: req.b,
        judgment,
        origin: "manual".to_string(),
        model_version: None,
        probability: None,
        candidate_channels: None,
        features: None,
        evidence: None,
        note: Some(note.to_string()),
        supersedes_id: None,
    };
    if let Err(e) = state.db.record_identity_feedback(feedback).await {
        return db_error_response(e);
    }
    respond::json(StatusCode::OK, json!({ "ok": true }))
}

/// The RELATE-tier version-kind taxonomy the dedup pipeline itself can
/// emit (`docs/CONFIG_REFERENCE.md`'s `relate(kind, conf, reason)`
/// constructor) — "related but not the same entry", distinct from the
/// `same_identity`/`different_identity` pair `link`/`unlink` own. Kept as
/// an explicit allowlist so a typo'd or malicious `kind` can't land an
/// arbitrary string in `entry_relation.kind`; also excludes that pair's own
/// kinds (and the pipeline's `"variant"` default, which
/// `soft_identity_projection_for_display` treats as a same-identity signal)
/// so this endpoint can't be used to sidestep the ledger-tracked link/unlink
/// path for those.
///
/// Deliberately does **not** include the dedup-v2 primitive-relation
/// predicates (`musicdb::{MEMBER_OF, DERIVED_FROM, PARTICIPATES_IN,
/// FACET_OF}`, docs/dedup-v2.md) — those are pipeline-only assertions for
/// now (e.g. `decide_track` relating a track to its instrumental via
/// `derived_from`), read-only in the player UI (`entry_relations` still
/// returns them; see `PRIMITIVE_RELATION_KIND_SET` in the frontend). Add a
/// kind here only once manual curation for it has actually been designed.
/// `derived_from` can still be removed and restored (`TOGGLE_KINDS`).
const RELATE_KINDS: &[&str] = &[
    "alt_version",
    "live",
    "remix",
    "instrumental",
    "cover",
    "medley",
    "release_variant",
    "in_release_group",
    "same_artist",
];

/// Primitive-relation kinds a person may tombstone and re-enable, though
/// not create. A tombstoned `derived_from` row stays down: softmatch skips
/// pairs with a rejected edition row (`KnownRelations::already_related`),
/// and the edition/identity projections read enabled rows only. New
/// `derived_from` rows come from `/api/relations/derive`, which records
/// their direction.
const TOGGLE_KINDS: &[&str] = &[DERIVED_FROM];

#[derive(Deserialize)]
struct RelateRequest {
    a: i64,
    b: i64,
    kind: String,
}

fn parse_relate_body(body: &[u8], toggle: bool) -> Result<RelateRequest, HyperResponse> {
    let req: RelateRequest = serde_json::from_slice(body)
        .map_err(|e| respond::error(StatusCode::BAD_REQUEST, "invalid_input", &e.to_string()))?;
    if req.a == req.b {
        return Err(respond::error(
            StatusCode::BAD_REQUEST,
            "invalid_input",
            "relation endpoints must differ",
        ));
    }
    let kind = req.kind.as_str();
    let allowed = RELATE_KINDS.contains(&kind) || (toggle && TOGGLE_KINDS.contains(&kind));
    if !allowed {
        return Err(respond::error(
            StatusCode::BAD_REQUEST,
            "invalid_input",
            &format!("unknown relation kind {:?}", req.kind),
        ));
    }
    Ok(req)
}

/// `POST /api/relations/relate` — asserts a version-kind relation (e.g.
/// `cover`, `remix`, `same_artist` — see `RELATE_KINDS`) directly via
/// `MusicDb::upsert_relation`, the same path the automatic dedup pipeline's
/// own RELATE verdicts use (`pipeline::softmatch`), confidence 1.0 and
/// origin "manual". Deliberately not routed through
/// `record_identity_feedback`/`dedup_feedback` like `link`/`unlink`: that
/// ledger exists to calibrate the same/different identity boundary, and a
/// version-kind annotation isn't an identity judgment — it doesn't affect
/// `soft_identity_projection` (only `same_identity` and, for display,
/// `"variant"` do).
async fn relate_entries(state: &Arc<AppState>, body: &[u8]) -> HyperResponse {
    let req = match parse_relate_body(body, false) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    if let Err(e) = state
        .db
        .upsert_relation(req.a, req.b, &req.kind, 1.0, "manual", None)
        .await
    {
        return db_error_response(e);
    }
    respond::json(StatusCode::OK, json!({ "ok": true }))
}

/// `POST /api/relations/unrelate` — the inverse of `relate`: tombstones
/// (disables, doesn't delete) the one exact `(a, b, kind)` row via
/// `MusicDb::set_relation_enabled`, mirroring how `unlink` never deletes
/// provenance either. `POST /api/relations/restore` re-enables it, keeping
/// its origin and metadata (a `derived_from` row's direction). Both also
/// take `TOGGLE_KINDS`. A pair with no such row is a no-op (`ok: true`
/// either way) rather than an error — the UI only ever offers these for a
/// relation it just showed, so a mismatch here would mean the graph view
/// and the DB had already drifted apart.
async fn set_relation_enabled(state: &Arc<AppState>, body: &[u8], enabled: bool) -> HyperResponse {
    let req = match parse_relate_body(body, true) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    if let Err(e) = state
        .db
        .set_relation_enabled(req.a, req.b, &req.kind, enabled)
        .await
    {
        return db_error_response(e);
    }
    respond::json(StatusCode::OK, json!({ "ok": true }))
}

#[derive(Deserialize)]
struct DeriveRequest {
    original: i64,
    derived: i64,
    transformation: Option<String>,
}

/// `POST /api/relations/derive` `{"original", "derived", "transformation"}`
/// — records that `derived` is an edition of `original` made by
/// `transformation` (`"instrumental"`, `"live"`, ...; null for an
/// unspecified alternate version), replacing whatever the pair's
/// `derived_from` edge said (see `MusicDb::set_edition_derivation`). This is
/// how the now-playing drawer fixes which editions fold into their original
/// (`EditionProjection::rank_target`).
async fn derive_edition(state: &Arc<AppState>, body: &[u8]) -> HyperResponse {
    let req: DeriveRequest = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(e) => return respond::error(StatusCode::BAD_REQUEST, "invalid_input", &e.to_string()),
    };
    if let Err(e) = state
        .db
        .set_edition_derivation(req.original, req.derived, req.transformation.as_deref())
        .await
    {
        return db_error_response(e);
    }
    respond::json(StatusCode::OK, json!({ "ok": true }))
}

/// `POST /api/songs/edit` `{"op": "detach" | "set_original" | "set_parent"
/// | "move" | "derive" | "relate" | "disable" | "enable", ...}` — edits a version of a song as a whole (see
/// `musicdb::SongEdit`) and returns `{"undo": [...]}`: the rows it changed
/// as they were, for `/api/relations/rows`. A `different_song` block in
/// the way is a 409 `blocked`, which `set_parent` with `"unblock": true`
/// lifts.
async fn edit_song(state: &Arc<AppState>, body: &[u8]) -> HyperResponse {
    let edit: SongEdit = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(e) => return respond::error(StatusCode::BAD_REQUEST, "invalid_input", &e.to_string()),
    };
    if let SongEdit::Relate { kind, .. } = &edit
        && !RELATE_KINDS.contains(&kind.as_str())
    {
        return respond::error(
            StatusCode::BAD_REQUEST,
            "invalid_input",
            &format!("unknown relation kind {kind:?}"),
        );
    }
    match state.db.edit_song(edit).await {
        Ok(undo) => respond::json(StatusCode::OK, json!({ "undo": undo })),
        Err(e) => db_error_response(e),
    }
}

#[derive(Deserialize)]
struct RowsRequest {
    rows: Vec<RowImage>,
}

/// `POST /api/relations/rows` `{"rows": [...]}` — writes relation rows back
/// as an earlier edit's `undo` recorded them, and returns `{"redo": [...]}`,
/// the rows it replaced, which this same endpoint takes to redo.
async fn restore_relation_rows(state: &Arc<AppState>, body: &[u8]) -> HyperResponse {
    let req: RowsRequest = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(e) => return respond::error(StatusCode::BAD_REQUEST, "invalid_input", &e.to_string()),
    };
    match state.db.restore_relation_rows(req.rows).await {
        Ok(redo) => respond::json(StatusCode::OK, json!({ "redo": redo })),
        Err(e) => db_error_response(e),
    }
}
