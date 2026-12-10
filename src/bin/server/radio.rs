//! What the radio sources (`spotify_radio`, `youtube_radio`) share: the
//! request, matching a radio's tracks to library entries, and importing
//! the ones the library lacks.
//!
//! A source answers `POST /api/radio/<source>` `{"seeds": [entry_id],
//! "skip"?: [entry_id], "limit"?, "options"?}` with `{"seed", "entries",
//! "tracks", "importing", ...}`. `options` (all on by default):
//! `signed_in` (use the account the source is signed in with, where that
//! changes anything), `import` (import missing tracks; off, a radio counts
//! only tracks already in the library), `related` (youtube.com's related
//! videos) and `fallback` (YouTube Music's Supermix when no seed fits).
//! The answer:
//! - `seed`: what the radio was started from, or null when no seed fits
//!   (and everything else is empty);
//! - `entries`: library entries in radio order, at most `limit`, one per
//!   edition group, none in the group of a `skip` entry or the seed;
//! - `tracks`: every radio track, with its library `entry_id` or null, and
//!   `stub` when this request saved it;
//! - `importing`: how many radio tracks missing from the library were sent
//!   to an `ingest` job (`no_fetch_discography`) by this request.
//!
//! A missing track is first saved as a stub entry (its URL and the radio's
//! title, `ingest::save_stubs`), which takes a moment, so `entries` can
//! include it at once; the import then fills the same entry in. Imports
//! are one job per request, one import run for all its tracks, so they
//! share fetches and a single soft-dedup pass. Every source's jobs share
//! one queue and run one at a time: a dozen concurrent imports starve the
//! database and memory.

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, LazyLock, Mutex},
};

use hyper::{Method, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tracing::warn;

use musiclib_rs::{
    pipeline::{ingest, state::StubInfo},
    providers::types::EntryType,
};

use crate::{
    entries::component_members,
    jobs::{JobMeta, Trigger},
    player::{fetch_options_dir, spawn_ingest_job},
    respond::{self, HyperResponse},
    state::AppState,
};

/// Fetch options for importing radio tracks: the track, its album and
/// artists as stubs, no discographies.
const IMPORT_FETCH_OPTIONS: &str = "no_fetch_discography";
const DEFAULT_LIMIT: usize = 20;

#[derive(Deserialize)]
pub struct RadioRequest {
    pub seeds: Vec<i64>,
    #[serde(default)]
    pub skip: Vec<i64>,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    pub options: RadioOptions,
}

/// A profile's choices for its radio; see the module docs.
#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(default)]
pub struct RadioOptions {
    pub signed_in: bool,
    pub import: bool,
    pub related: bool,
    pub fallback: bool,
}

impl Default for RadioOptions {
    fn default() -> Self {
        Self {
            signed_in: true,
            import: true,
            related: true,
            fallback: true,
        }
    }
}

impl RadioRequest {
    pub fn limit(&self) -> usize {
        self.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, 100)
    }
}

/// A radio source: its tracks' provider (`entry_source.source`) and its
/// name in job labels.
pub struct Source {
    pub provider: &'static str,
    pub label: &'static str,
}

/// One radio track, by its canonical source URL.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RadioTrack {
    pub url: String,
    pub name: Option<String>,
    pub artists: Vec<String>,
    pub album: Option<String>,
    /// Whether to import it when the library lacks it. Off for tracks that
    /// only count once in the library (youtube.com's related videos, which
    /// aren't all music).
    #[serde(skip)]
    pub import: bool,
}

/// The POST handler around `recommend`, for source `name`.
pub async fn route<F, Fut>(name: &str, method: &Method, body: &[u8], recommend: F) -> HyperResponse
where
    F: FnOnce(RadioRequest) -> Fut,
    Fut: Future<Output = anyhow::Result<Value>>,
{
    if *method != Method::POST {
        return respond::method_not_allowed();
    }
    let req: RadioRequest = match serde_json::from_slice(body) {
        Ok(r) => r,
        Err(e) => return respond::error(StatusCode::BAD_REQUEST, "invalid_input", &e.to_string()),
    };
    match recommend(req).await {
        Ok(body) => respond::json(StatusCode::OK, body),
        Err(e) => {
            warn!("{name} radio: {e:#}");
            respond::error(StatusCode::BAD_GATEWAY, "radio_failed", &format!("{e:#}"))
        }
    }
}

/// The first of `seeds` with a live `source` identifier that `pick`
/// accepts in its identity component, preferring the seed's own sources:
/// `(entry, identifier, what pick returned)`.
pub async fn find_seed(
    state: &Arc<AppState>,
    seeds: &[i64],
    source: &str,
    pick: impl Fn(&str) -> Option<String>,
) -> anyhow::Result<Option<(i64, String, String)>> {
    for &seed in seeds {
        let members = component_members(&state.db, seed).await?;
        let pairs: Vec<(String, String)> = state
            .db
            .pairs_by_entry_ids(&members)
            .await?
            .into_iter()
            .filter(|(s, id)| s == source && pick(id).is_some())
            .collect();
        let mut rows = state.db.source_rows_for_pairs(&pairs).await?;
        rows.retain(|r| r.gone_at.is_none());
        rows.sort_by_key(|r| (r.entry_id != seed, r.identifier.clone()));
        if let Some(row) = rows.into_iter().next() {
            let picked = pick(&row.identifier).expect("filtered to accepted identifiers");
            return Ok(Some((seed, row.identifier, picked)));
        }
    }
    Ok(None)
}

/// Matches `tracks` (identifiers of `source`'s provider) to the library, picks the
/// entries to recommend, and imports the missing tracks. The answer's
/// `entries`, `tracks` and `importing`, plus the `extra` fields.
pub async fn answer(
    state: &Arc<AppState>,
    source: &Source,
    tracks: &[RadioTrack],
    seed_entry: Option<i64>,
    seed_url: &str,
    req: &RadioRequest,
    extra: Value,
) -> anyhow::Result<Value> {
    let pairs: Vec<(String, String)> = tracks
        .iter()
        .map(|t| (source.provider.to_string(), t.url.clone()))
        .collect();
    let mut in_library: HashMap<String, i64> = state
        .db
        .source_rows_for_pairs(&pairs)
        .await?
        .into_iter()
        .filter(|r| r.gone_at.is_none())
        .map(|r| (r.identifier, r.entry_id))
        .collect();

    // Tracks the library lacks are saved as stubs at once, so this answer
    // can recommend them; the import below fills them in.
    let missing: Vec<&RadioTrack> = tracks
        .iter()
        .filter(|t| req.options.import && t.import && !in_library.contains_key(&t.url))
        .collect();
    let stubbed = save_stubs(state, source.label, &missing).await;
    in_library.extend(stubbed.iter().map(|(url, &id)| (url.clone(), id)));

    let mut ids: Vec<i64> = in_library.values().copied().collect();
    ids.extend(&req.skip);
    ids.extend(seed_entry);
    let groups = state.db.display_groups(&ids).await?;
    let mut taken: HashSet<i64> = req
        .skip
        .iter()
        .chain(seed_entry.as_ref())
        .map(|&id| groups.group_of(id))
        .collect();
    let entries: Vec<i64> = tracks
        .iter()
        .filter_map(|t| in_library.get(&t.url).copied())
        .filter(|&id| taken.insert(groups.group_of(id)))
        .take(req.limit())
        .collect();

    let importing = import(state, source.label, &missing, seed_url).await;

    let tracks: Vec<Value> = tracks
        .iter()
        .map(|t| {
            json!({
                "entry_id": in_library.get(&t.url),
                "stub": stubbed.contains_key(&t.url),
                "track": t,
            })
        })
        .collect();
    let mut body = json!({ "entries": entries, "tracks": tracks, "importing": importing });
    if let (Some(body), Value::Object(extra)) = (body.as_object_mut(), extra) {
        body.extend(extra);
    }
    Ok(body)
}

/// Saves `tracks` as stub entries (`ingest::save_stubs`): url → entry id
/// for those stored. Saves run one at a time, so two radios naming the same
/// track don't race to create it.
async fn save_stubs(
    state: &Arc<AppState>,
    label: &str,
    tracks: &[&RadioTrack],
) -> HashMap<String, i64> {
    static SAVING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    if tracks.is_empty() {
        return HashMap::new();
    }
    let _saving = SAVING.lock().await;
    let stubs = tracks
        .iter()
        .map(|t| {
            let info = StubInfo {
                entry_type: EntryType::Track,
                name: t.name.clone(),
                duration_ms: None,
                image: None,
            };
            (t.url.clone(), info)
        })
        .collect();
    match ingest::save_stubs(&state.db, &state.providers, stubs).await {
        Ok(ids) => tracks
            .iter()
            .zip(ids)
            .filter_map(|(t, id)| Some((t.url.clone(), id?)))
            .collect(),
        Err(e) => {
            warn!(
                "{label}: couldn't save {} track stub(s): {e:#}",
                tracks.len()
            );
            HashMap::new()
        }
    }
}

struct Imports {
    /// Track URLs already sent to an ingest job by this process, so a
    /// radio asked for again doesn't import them twice.
    sent: Mutex<HashSet<String>>,
    /// One permit: radio import jobs run one after another.
    gate: Arc<tokio::sync::Semaphore>,
}

static IMPORTS: LazyLock<Imports> = LazyLock::new(|| Imports {
    sent: Mutex::new(HashSet::new()),
    gate: Arc::new(tokio::sync::Semaphore::new(1)),
});

/// Sends the `tracks` not imported before to one ingest job (one run for
/// all of them); returns how many it sent. `label` names the radio in the jobs' labels.
async fn import(
    state: &Arc<AppState>,
    label: &str,
    tracks: &[&RadioTrack],
    seed_url: &str,
) -> usize {
    let fresh: Vec<&RadioTrack> = {
        let mut sent = IMPORTS.sent.lock().unwrap();
        tracks
            .iter()
            .copied()
            .filter(|t| sent.insert(t.url.clone()))
            .collect()
    };
    if fresh.is_empty() {
        return 0;
    }
    let Some((pool, options_id)) =
        musiclib_rs::fetch_presets::resolve(&fetch_options_dir(), IMPORT_FETCH_OPTIONS, "main")
            .await
    else {
        warn!("{label}: fetch options {IMPORT_FETCH_OPTIONS:?} missing; not importing");
        let mut sent = IMPORTS.sent.lock().unwrap();
        for t in &fresh {
            sent.remove(&t.url);
        }
        return 0;
    };
    let names: Vec<String> = fresh
        .iter()
        .map(|t| t.name.clone().unwrap_or_else(|| t.url.clone()))
        .collect();
    let meta = JobMeta {
        label: format!(
            "Import {} {label} track{}: {}",
            fresh.len(),
            if fresh.len() == 1 { "" } else { "s" },
            names.join(", ")
        ),
        trigger: Trigger::Manual,
        params: json!({
            "queries": fresh.iter().map(|t| &t.url).collect::<Vec<_>>(),
            "fetch_options": { "file": IMPORT_FETCH_OPTIONS, "entry_point": "main" },
            "refresh": false,
            "radio_seed": seed_url,
        }),
    };
    spawn_ingest_job(
        state,
        fresh.iter().map(|t| t.url.clone()).collect(),
        pool,
        options_id,
        Arc::clone(&state.providers),
        meta,
        Some(Arc::clone(&IMPORTS.gate)),
    );
    fresh.len()
}
