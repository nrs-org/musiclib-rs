//! The library update as a job (`pipeline::update`), and providers that
//! refresh listings for jobs that ask to. See docs/plan-update-roots.md.
//!
//! - `POST /api/update` `{"root_ids"?, "quota_budget"?}` starts the update:
//!   `202` with a `job_id`, polled at `GET /api/jobs/:id` like an ingest.
//!   Without `root_ids` it runs every enabled root; with them, those roots
//!   (disabled ones too). `quota_budget` defaults to 8000 YouTube units for
//!   the day. `full: true` walks every root in full instead of pruning what
//!   earlier runs fetched (`pipeline::update`). Only one update runs at a
//!   time: `409` while one is running.
//!   The job's result is `pipeline::update::UpdateReport`.
//!   An update of every enabled root also promotes name-only songs
//!   (`pipeline::promote`; `"promote": false` skips it, `true` adds it to an
//!   update of chosen roots; `MUSICLIB_PROMOTE=off` turns it off).

use std::{
    sync::{Arc, Mutex, atomic::Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use hyper::{Method, StatusCode};
use musiclib_rs::{
    fetch_presets,
    http::usage::{self, Usage},
    pipeline::{
        promote::PromoteConfig,
        update::{
            PromoteRequest, RootOutcome, UpdateContext, UpdateOptions, UpdateStep, run_update,
        },
    },
    providers::{
        FetchProvider,
        listing::{ListingMode, ListingStore},
        registry::build_providers_with_listings,
    },
};
use serde::Deserialize;
use serde_json::json;

use crate::{
    ingest_progress::JobProgressSink,
    respond::{self, HyperResponse},
    state::AppState,
};

const PATH: &str = "/api/update";

pub fn handles(path: &str) -> bool {
    path == PATH
}

pub async fn route(state: &Arc<AppState>, method: &Method, body: &[u8]) -> HyperResponse {
    match *method {
        Method::POST => start(state, body).await,
        _ => respond::method_not_allowed(),
    }
}

/// Providers over a fresh listing store in refresh mode, with no budget:
/// for an ingest that asks to see new items now.
pub async fn refreshing_providers(
    state: &AppState,
) -> anyhow::Result<Arc<Vec<Arc<dyn FetchProvider>>>> {
    let listings = Arc::new(
        ListingStore::new(state.listing_db.clone(), ListingMode::Auto)
            .await?
            .with_kind_modes(state.registry.listings.clone()),
    );
    let http = Arc::clone(&state.http);
    Ok(Arc::new(build_providers_with_listings(
        &state.registry,
        http,
        Some(listings),
    )?))
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct UpdateBody {
    #[serde(default)]
    root_ids: Option<Vec<i64>>,
    #[serde(default)]
    quota_budget: Option<u64>,
    #[serde(default)]
    full: bool,
    #[serde(default)]
    promote: Option<bool>,
}

/// Clears `AppState::updating` however the job ends (including a cancel,
/// which drops the task).
struct Running(Arc<AppState>);

impl Drop for Running {
    fn drop(&mut self) {
        self.0.updating.store(false, Ordering::SeqCst);
    }
}

/// Reports each `UpdateStep` as the job's stage, with an `update` detail
/// field: the current step and every root's outcome so far.
fn step_reporter(
    sink: Arc<JobProgressSink>,
    total: usize,
) -> Arc<dyn Fn(UpdateStep) + Send + Sync> {
    let done: Mutex<Vec<RootOutcome>> = Mutex::new(Vec::new());
    Arc::new(move |step: UpdateStep| {
        let (stage, message) = match &step {
            UpdateStep::Mirror { at, target } => (
                "mirror".to_string(),
                match (at, target) {
                    (Some(at), Some(target)) => {
                        format!("syncing the MusicBrainz mirror: packet {at} of {target}")
                    }
                    (Some(at), None) => format!("syncing the MusicBrainz mirror: packet {at}"),
                    _ => "syncing the MusicBrainz mirror".to_string(),
                },
            ),
            UpdateStep::Preset {
                index,
                of,
                file,
                roots,
                ..
            } => (
                format!("preset {index}/{of}"),
                format!("{file}: {roots} root(s)"),
            ),
            UpdateStep::RootDone(outcome) => {
                done.lock().unwrap().push(outcome.clone());
                let n = done.lock().unwrap().len();
                (sink.current_stage(), format!("{n} of {total} root(s) done"))
            }
            UpdateStep::FullRefresh => (
                "full_refresh".to_string(),
                "refreshing the oldest listings with the budget left".to_string(),
            ),
            UpdateStep::Promote { done, of } => (
                "promote".to_string(),
                format!("getting full info for name-only songs: {done} of {of}"),
            ),
            UpdateStep::ArtistLinks => (
                "artist_links".to_string(),
                "checking artist accounts against MusicBrainz".to_string(),
            ),
            UpdateStep::SoftDedup => (
                "soft_dedup".to_string(),
                "soft-dedup of everything that changed".to_string(),
            ),
        };
        let value = json!({
            "step": step,
            "roots_total": total,
            "roots_done": *done.lock().unwrap(),
        });
        sink.step(stage, "update", value, message);
    })
}

async fn start(state: &Arc<AppState>, body: &[u8]) -> HyperResponse {
    let req: UpdateBody = if body.iter().all(u8::is_ascii_whitespace) {
        UpdateBody::default()
    } else {
        match serde_json::from_slice(body) {
            Ok(r) => r,
            Err(e) => {
                return respond::error(StatusCode::BAD_REQUEST, "invalid_input", &e.to_string());
            }
        }
    };
    let all = match state.db.update_roots().await {
        Ok(roots) => roots,
        Err(e) => {
            return respond::error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                &e.to_string(),
            );
        }
    };
    let roots: Vec<_> = match &req.root_ids {
        None => all.into_iter().filter(|r| r.enabled).collect(),
        Some(ids) => {
            if let Some(missing) = ids.iter().find(|id| !all.iter().any(|r| r.id == **id)) {
                return respond::error(
                    StatusCode::BAD_REQUEST,
                    "invalid_input",
                    &format!("no root {missing}"),
                );
            }
            all.into_iter().filter(|r| ids.contains(&r.id)).collect()
        }
    };
    if roots.is_empty() {
        return respond::error(
            StatusCode::BAD_REQUEST,
            "invalid_input",
            "no roots to update",
        );
    }
    if state.updating.swap(true, Ordering::SeqCst) {
        return respond::error(
            StatusCode::CONFLICT,
            "conflict",
            "an update is already running",
        );
    }
    let running = Running(Arc::clone(state));

    let config = PromoteConfig::from_env();
    let promote = req
        .promote
        .unwrap_or(config.enabled && req.root_ids.is_none())
        .then(|| PromoteRequest {
            cap: config.cap,
            #[cfg(feature = "nrs")]
            nrs_url: Some(state.nrs_url.clone()),
            #[cfg(not(feature = "nrs"))]
            nrs_url: std::env::var("NRS_APP_URL").ok(),
        });

    let job_state = Arc::clone(state);
    let meta = crate::jobs::JobMeta {
        label: match roots.as_slice() {
            [root] => format!("Update {}", root.url),
            _ => format!("Library update: {} roots", roots.len()),
        },
        trigger: crate::jobs::Trigger::Manual,
        params: json!({
            "root_ids": roots.iter().map(|r| r.id).collect::<Vec<_>>(),
            "quota_budget": req.quota_budget,
            "full": req.full,
            "promote": promote.is_some(),
        }),
    };
    let opts = UpdateOptions {
        quota_budget: Some(req.quota_budget.unwrap_or(8000)),
        full: req.full,
        ..UpdateOptions::default()
    };
    let job_id = state.jobs.spawn("update", meta, move |handle| async move {
        let _running = running;
        handle.progress(
            "updating",
            format!(
                "syncing the MusicBrainz mirror, then {} root(s)",
                roots.len()
            ),
        );
        let usage = Usage::new();
        let sink = JobProgressSink::new(handle.clone(), Arc::clone(&usage));
        let on_step = step_reporter(Arc::clone(&sink), roots.len());
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        // Off the main thread: see `offload`.
        let result = crate::offload::run(usage::scope(Arc::clone(&usage), async move {
            run_update(
                UpdateContext {
                    db: &job_state.db,
                    registry: &job_state.registry,
                    http: Arc::clone(&job_state.http),
                    listing_db: job_state.listing_db.clone(),
                    ledger: Arc::clone(&job_state.ledger),
                    youtube_quota: usage.youtube_counter(),
                    soft_cfg: job_state.soft_cfg.as_ref(),
                    progress: Some(sink),
                    on_step: Some(on_step),
                    fetch_options_dir: fetch_presets::dir(),
                    promote,
                },
                &roots,
                &opts,
                now,
            )
            .await
        }))
        .await;
        match result {
            Ok(report) => handle.succeed(serde_json::to_value(&report).unwrap_or_default()),
            Err(e) => handle.fail("update_failed", format!("{e:#}")),
        }
    });

    respond::json(
        StatusCode::ACCEPTED,
        json!({ "job_id": job_id, "op": "update", "status": "pending" }),
    )
}
