//! Local HTTP server for musiclib-rs. Two independent route groups, each
//! behind its own Cargo feature (both on by default):
//!
//! - `store_protocol`: server side of the NRS Store Protocol
//!   (`nrs-org/nrs`'s `store-protocol/specification.md`) for the `music`
//!   entry type — this is what an `nrs-app` talks to.
//! - `player`: musiclib-rs's own read-only library/playback API plus a
//!   minimal static frontend — docs/plan-video-player.md Phase 1/2.
//! - `nrs` (needs `player`): the player's optional NRS extension — scores
//!   for the shuffle mix, the now-playing scoring drawer, and listening
//!   time exported to NRS (docs/plan-listen-and-score.md). Without it, or
//!   with no NRS app running, the player works the same minus those.
//!
//! Both share one `MusicDb` connection so exactly one process owns writes to
//! `musiclib.db`; hand-rolled hyper (no framework), matching the existing
//! `src/bin/ytdlp_server.rs`.

// Handlers return a ready `HyperResponse` as their error type; boxing the
// body (for SSE, see `respond::HyperResponse`) pushed it past clippy's size
// threshold, and these are one-per-request values, not hot-path ones.
#![allow(clippy::result_large_err)]

mod allocator;
// The player's shared half lives in the library, so the edge server can
// serve it too (docs/plan-edge-server.md).
pub(crate) use musiclib_rs::player::{cover, entries, respond};
#[cfg(feature = "player")]
pub(crate) use musiclib_rs::player::{library, playback, privacy, recommend_profiles};
#[cfg(feature = "player")]
mod credit_edit;
#[cfg(all(feature = "discord_presence", unix))]
mod discord_presence;
mod idle;
pub(crate) use musiclib_rs::fetch_presets as fetch_options;
#[cfg(feature = "player")]
mod edge_relay;
#[cfg(feature = "player")]
mod edge_sync;
#[cfg(feature = "player")]
mod find_source;
mod ingest_progress;
mod jobs;
#[cfg(feature = "player")]
mod jobs_api;
#[cfg(feature = "player")]
use musiclib_rs::player::lastfm;
mod local_reload;
#[cfg(feature = "media_controls")]
mod media_controls;
#[cfg(feature = "nrs")]
mod nrs_bridge;
#[cfg(feature = "nrs")]
mod nrs_pool;
mod offload;
#[cfg(feature = "player")]
mod player;
#[cfg(feature = "player")]
mod radio;
#[cfg(feature = "player")]
mod roots;
#[cfg(feature = "player")]
use musiclib_rs::player::spotify_auth;
#[cfg(feature = "player")]
mod spotify_radio;
mod state;
#[cfg(feature = "store_protocol")]
mod store_protocol;
#[cfg(feature = "player")]
mod unmerge;
#[cfg(feature = "player")]
mod update;
#[cfg(feature = "player")]
mod youtube_account;
#[cfg(feature = "player")]
mod youtube_history;
#[cfg(feature = "player")]
mod youtube_radio;

use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{Arc, atomic::AtomicU64},
};

use anyhow::Context as _;
use clap::Parser;
use http_body_util::BodyExt;
use hyper::{Request, body::Incoming, server::conn::http1, service::service_fn};
use hyper_util::rt::TokioIo;
use musiclib_rs::{
    app_dirs,
    http::{HttpClientConfig, quota::QuotaLedger},
    httpcache,
    musicdb::MusicDb,
    pipeline::softmatch::default_soft_match_config,
    providers::{
        fetch_options_yaml::load_from_file,
        listing::{ListingMode, ListingStore},
        registry::{RegistryConfig, build_providers_with_listings},
    },
};
use tracing::{info, warn};

use jobs::JobManager;
use respond::HyperResponse;
use state::AppState;

type BoxError = Box<dyn std::error::Error + Send + Sync>;

#[derive(Parser, Debug)]
#[command(version, about)]
struct Args {
    /// Music library database. Defaults to <data_dir>/musiclib.db.
    #[arg(long)]
    db: Option<String>,
    /// Provider credentials config. Defaults to <config_dir>/providers.yaml.
    #[arg(long)]
    registry_config: Option<String>,
    /// HTTP client config. Defaults to <config_dir>/http.yaml.
    #[arg(long)]
    http_config: Option<String>,
    /// Fetch-options YAML used by the store-protocol `ingest` job. A bare
    /// filename resolves relative to <config_dir>/fetch_options/. Defaults to
    /// a single level deep, matching the `import` CLI's fallback.
    #[arg(long)]
    fetch_options: Option<String>,
    /// Listen address.
    #[arg(long, default_value = "127.0.0.1:4600")]
    listen: String,
    /// NRS app the player's NRS extension talks to. Defaults to
    /// `$NRS_APP_URL`, then http://127.0.0.1:3737. Nothing waits on it: the
    /// player works without it running.
    #[cfg(feature = "nrs")]
    #[arg(long)]
    nrs_url: Option<String>,
    /// Where browsers reach the NRS app, for the player's "Open in NRS"
    /// links — e.g. a tailnet HTTPS name when `--nrs-url` is loopback.
    /// Defaults to `$NRS_APP_PUBLIC_URL`, then the NRS URL itself.
    #[cfg(feature = "nrs")]
    #[arg(long)]
    nrs_public_url: Option<String>,
    /// Optional path to the rebalance tool's `state.sqlite` holding frozen
    /// score anchor ladders. Read-only; defaults to `$NRS_ANCHORS_DB`.
    #[cfg(feature = "nrs")]
    #[arg(long)]
    nrs_anchors_db: Option<std::path::PathBuf>,
    /// Don't publish the player session to the OS media controls (MPRIS),
    /// e.g. for a second server on the same desktop.
    #[cfg(feature = "media_controls")]
    #[arg(long)]
    no_media_controls: bool,
    /// Discord application whose Rich Presence shows the session's track
    /// (the application's name heads the card). Defaults to
    /// `$DISCORD_CLIENT_ID`; with neither, no presence.
    #[cfg(feature = "discord_presence")]
    #[arg(long)]
    discord_client_id: Option<String>,
    #[command(flatten)]
    dirs: musiclib_rs::app_dirs::DirArgs,
}

async fn load_config<T: Default + serde::de::DeserializeOwned>(
    explicit: Option<&str>,
    default: &Path,
) -> anyhow::Result<T> {
    let path = match explicit {
        Some(p) => PathBuf::from(p),
        None if default.exists() => default.to_owned(),
        None => return Ok(T::default()),
    };
    let text = tokio::fs::read_to_string(&path)
        .await
        .with_context(|| format!("reading {}", path.display()))?;
    Ok(serde_yaml_ng::from_str(&text)?)
}

fn resolve_fetch_options(s: &str) -> PathBuf {
    let p = Path::new(s);
    if p.is_absolute() || p.components().count() > 1 {
        p.to_owned()
    } else {
        app_dirs::config_dir().join("fetch_options").join(p)
    }
}

async fn handle(state: Arc<AppState>, req: Request<Incoming>) -> Result<HyperResponse, BoxError> {
    // The hosted PWA's origin (`MUSICLIB_CORS_ORIGINS`): answer its
    // preflights here, and let it read every other response.
    let origin = respond::cors::origin_if_allowed(req.headers());
    if let Some(origin) = &origin {
        if req.method() == hyper::Method::OPTIONS {
            return Ok(respond::cors::preflight(req.headers(), origin.clone()));
        }
    }
    let wire = respond::WireRequest::of(&req);
    let response = route_request(state, req).await?;
    let mut response = respond::on_the_wire(&wire, response).await;
    if let Some(origin) = origin {
        respond::cors::apply(&mut response, origin);
    }
    Ok(response)
}

async fn route_request(
    state: Arc<AppState>,
    req: Request<Incoming>,
) -> Result<HyperResponse, BoxError> {
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let query = req.uri().query().unwrap_or("").to_string();
    let body = req.into_body().collect().await?.to_bytes();

    #[cfg(feature = "store_protocol")]
    if store_protocol::handles(&path) {
        return Ok(store_protocol::route(&state, &method, &path, &query, body).await);
    }
    #[cfg(feature = "nrs")]
    if nrs_bridge::handles(&path) {
        return Ok(nrs_bridge::route(&state, &method, &path, &query, body).await);
    }
    #[cfg(feature = "player")]
    if lastfm::handles(&path) {
        return Ok(lastfm::route(&state.lastfm, &state.db, &method, &path, body).await);
    }
    // Before `spotify_auth`, which has the rest of `/api/spotify/`.
    #[cfg(feature = "player")]
    if edge_relay::handles(&path) {
        return Ok(edge_relay::RELAY.route(&method, &path, &query).await);
    }
    #[cfg(feature = "player")]
    if spotify_auth::handles(&path) {
        return Ok(spotify_auth::route(&state.spotify, &method, &path, body).await);
    }
    #[cfg(feature = "player")]
    if radio::handles_flush(&path) {
        return Ok(radio::route_flush(&state, &method, &body).await);
    }
    #[cfg(feature = "player")]
    if spotify_radio::handles(&path) {
        return Ok(spotify_radio::route(&state, &method, body).await);
    }
    #[cfg(feature = "player")]
    if youtube_account::handles(&path) {
        return Ok(youtube_account::route(&method, &path, body).await);
    }
    #[cfg(feature = "player")]
    if youtube_history::handles(&path) {
        return Ok(youtube_history::route(&state, &method, &body).await);
    }
    #[cfg(feature = "player")]
    if youtube_radio::handles(&path) {
        return Ok(youtube_radio::route(&state, &path, &method, body).await);
    }
    #[cfg(feature = "player")]
    if roots::handles(&path) {
        return Ok(roots::route(&state, &method, &path, body).await);
    }
    #[cfg(feature = "player")]
    if update::handles(&path) {
        return Ok(update::route(&state, &method, &body).await);
    }
    #[cfg(feature = "player")]
    if jobs_api::handles(&path) {
        return Ok(jobs_api::route(&state, &method, &path, &respond::parse_query(&query)).await);
    }
    #[cfg(feature = "player")]
    if edge_sync::handles(&path) {
        return Ok(edge_sync::route(&state, &method, &path, body).await);
    }
    #[cfg(feature = "player")]
    if let Some(response) = player::route(&state, &method, &path, &query, &body).await {
        return Ok(response);
    }
    #[cfg(feature = "player")]
    if let Some(response) = library::route(&state, &method, &path, &query, body.clone(), |event| {
        youtube_history::report(&state, event)
    })
    .await
    {
        return Ok(response);
    }
    let _ = (&method, &path, &query, &body);
    Ok(respond::not_found())
}

/// Single-threaded runtime under a `LocalSet`: connection handling and job
/// tasks use `spawn_local`, not `tokio::spawn`, because the dedup scoring
/// pipeline's `rhai::Engine` isn't `Sync` (see `jobs::JobManager::spawn`).
/// Fine for a local, single-user server — concurrency here is about not
/// blocking on network I/O, not using multiple cores.
#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    allocator::cap_malloc_arenas();
    dotenv::dotenv().ok();
    // `EnvFilter::from_default_env()` shows nothing at all when `RUST_LOG`
    // isn't set — fine for the `import`/`dedup` CLIs, whose scripts always
    // set it explicitly, but this is a long-running background process
    // nobody launches with a `RUST_LOG=` prefix every time. Without a
    // fallback, import failures (`warn!` in `pipeline::importer`) and even
    // the startup/listening lines below were silently going nowhere — the
    // only reason the `@ShirakamiFubuki` panic surfaced at all was that a
    // Rust panic bypasses `tracing` and prints unconditionally. `RUST_LOG`
    // still overrides this when set.
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn,server=info")),
        )
        .init();

    let args = Args::parse();
    args.dirs.apply();
    let config_dir = app_dirs::config_dir();

    for path in app_dirs::ensure_default_configs(&config_dir)? {
        info!("Created default config: {}", path.display());
    }

    let registry_config: RegistryConfig = load_config(
        args.registry_config.as_deref(),
        &config_dir.join("providers.yaml"),
    )
    .await?;

    let mut http_config: HttpClientConfig =
        load_config(args.http_config.as_deref(), &config_dir.join("http.yaml")).await?;
    http_config.coalescer_rules = musiclib_rs::providers::registry::coalesce_rules();
    let youtube_quota = Arc::new(AtomicU64::new(0));
    http_config.youtube_quota_counter = Some(Arc::clone(&youtube_quota));
    // Listing snapshots and the quota ledger live in the HTTP cache DB (in
    // memory when there's none), as for the `import` CLI.
    let listing_db = httpcache::db::connect(
        http_config
            .db_cache
            .as_ref()
            .map_or_else(|| "sqlite::memory:".to_owned(), |c| c.path.clone()),
    )
    .await?;
    let ledger = Arc::new(QuotaLedger::new(listing_db.clone(), Arc::clone(&youtube_quota)).await?);
    {
        // Units count toward the day as they're spent, not only when a job
        // ends, so a killed server's spending still counts.
        let ledger = Arc::clone(&ledger);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(30));
            loop {
                interval.tick().await;
                if let Err(e) = ledger.flush().await {
                    warn!("recording YouTube quota use failed: {e}");
                }
            }
        });
    }
    let listings = Arc::new(
        ListingStore::new(listing_db.clone(), ListingMode::Cached)
            .await?
            .with_kind_modes(registry_config.listings.clone()),
    );

    let http = http_config.build().await?;

    let providers = build_providers_with_listings(&registry_config, http.clone(), Some(listings))?;
    // No providers still serves the library read-only (`resolve`, `lookup`,
    // the player API); only ingesting needs one.
    if providers.is_empty() {
        tracing::warn!("No providers available (no credentials?) -- ingest is disabled");
    }
    info!("Loaded {} provider(s)", providers.len());
    let providers = Arc::new(providers);

    let db_path = args
        .db
        .map(PathBuf::from)
        .unwrap_or_else(|| app_dirs::data_dir().join("musiclib.db"));
    tokio::fs::create_dir_all(db_path.parent().unwrap()).await?;
    let db = MusicDb::new(&format!("sqlite://{}?mode=rwc", db_path.display())).await?;

    let (pool, root_id) = match args.fetch_options.as_deref() {
        Some(s) => {
            let path = resolve_fetch_options(s);
            let (pool, root_id, _hash) = load_from_file(&path).await?;
            info!("Ingest fetch options: {}", path.display());
            (pool, root_id)
        }
        None => {
            info!("Ingest fetch options: default (1 level deep)");
            fetch_options::shallow()
        }
    };
    info!(
        "Import UI fetch-options presets: read fresh from {} on every request",
        config_dir.join("fetch_options").display()
    );

    let soft_cfg = default_soft_match_config();
    if soft_cfg.is_none() {
        info!(
            "No match script (<config_dir>/match.rhai or MUSICLIB_MATCH_SCRIPT); \
             online soft-dedup disabled for ingest jobs"
        );
    }

    #[cfg(feature = "nrs")]
    let nrs_url = args
        .nrs_url
        .or_else(|| std::env::var("NRS_APP_URL").ok())
        .unwrap_or_else(|| "http://127.0.0.1:3737".to_owned());
    #[cfg(feature = "nrs")]
    let nrs_public_url = args
        .nrs_public_url
        .or_else(|| std::env::var("NRS_APP_PUBLIC_URL").ok())
        .filter(|u| !u.is_empty())
        .unwrap_or_else(|| nrs_url.clone());
    #[cfg(feature = "nrs")]
    let nrs_anchors_db = args.nrs_anchors_db.or_else(|| {
        std::env::var("NRS_ANCHORS_DB")
            .ok()
            .filter(|p| !p.is_empty())
            .map(std::path::PathBuf::from)
    });

    // Jobs are recorded in the library DB; ones a previous run left
    // unfinished are closed as interrupted.
    let jobs = JobManager::new(Some(db.clone()));
    jobs.close_stale().await;

    #[cfg(feature = "player")]
    let core = musiclib_rs::player::Core::new(
        db,
        // Next to the DB, so a `--db` scratch library gets its own session.
        playback::PlaybackHub::load(db_path.with_file_name("playback.json")),
        Arc::new(recommend_profiles::Store::new(
            db_path.with_file_name("recommend_profiles.json"),
        )),
        musiclib_rs::player::ops::Writer::Direct,
    );
    let state = Arc::new(AppState {
        #[cfg(feature = "player")]
        core,
        #[cfg(not(feature = "player"))]
        db,
        providers,
        registry: Arc::new(registry_config),
        listing_db,
        ledger,
        updating: Default::default(),
        pool,
        root_id,
        soft_cfg,
        jobs,
        http,
        #[cfg(feature = "nrs")]
        nrs_url,
        #[cfg(feature = "nrs")]
        nrs_public_url,
        #[cfg(feature = "nrs")]
        nrs_anchors_db,
        #[cfg(feature = "nrs")]
        nrs_pool: Default::default(),
        #[cfg(feature = "player")]
        maybe_same: Default::default(),
        #[cfg(feature = "player")]
        spotify: spotify_auth::SpotifyAuth::load(db_path.with_file_name("spotify.json")),
        #[cfg(feature = "player")]
        lastfm: lastfm::LastFm::load(db_path.with_file_name("lastfm.json")),
        #[cfg(feature = "nrs")]
        nrs_bridge: Default::default(),
    });

    let addr: SocketAddr = args.listen.parse()?;
    let listener = tokio::net::TcpListener::bind(addr).await?;
    info!("server listening on {addr}");
    #[cfg(feature = "store_protocol")]
    info!("store protocol mounted at /nrs-store/v1");
    #[cfg(feature = "player")]
    info!("player API mounted at /api (frontend at /)");
    #[cfg(feature = "nrs")]
    info!(
        "NRS extension mounted at /api/nrs (NRS app: {})",
        state.nrs_url
    );

    let local = tokio::task::LocalSet::new();
    // Keep `display_group` current with writes from jobs, edits and other
    // processes; reads use the slower region walk until it is.
    {
        let db = state.db.clone();
        local.spawn_local(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(1));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                interval.tick().await;
                if let Err(e) = db.refresh_display_groups().await {
                    warn!("refreshing display groups failed: {e}");
                }
            }
        });
    }
    local.spawn_local(idle::run(Arc::clone(&state)));
    if let Some(config) = &state.registry.local {
        let base_dir = config.base_dir.clone().unwrap_or(std::env::current_dir()?);
        local.spawn_local(local_reload::run(state.db.clone(), base_dir));
    }
    #[cfg(feature = "player")]
    local.spawn_local(player::refresh_maybe_same_order(Arc::clone(&state)));
    #[cfg(feature = "player")]
    {
        let state = Arc::clone(&state);
        local.spawn_local(async move {
            state.lastfm.run(&state.db, &state.playback, None).await;
        });
    }
    #[cfg(feature = "player")]
    local.spawn_local(Arc::clone(&state.playback).persist_loop());
    #[cfg(feature = "player")]
    local.spawn_local(Arc::clone(&state.playback).fill_missing_titles(state.db.clone()));
    #[cfg(feature = "player")]
    local.spawn_local(Arc::clone(&state.playback).artist_loop(state.db.clone()));
    #[cfg(feature = "media_controls")]
    if !args.no_media_controls {
        local.spawn_local(media_controls::run(
            Arc::clone(&state.playback),
            state.db.clone(),
        ));
    }
    #[cfg(feature = "discord_presence")]
    if let Some(id) = args
        .discord_client_id
        .clone()
        .or_else(|| std::env::var("DISCORD_CLIENT_ID").ok())
        .filter(|id| !id.is_empty())
    {
        #[cfg(unix)]
        local.spawn_local(discord_presence::run(
            Arc::clone(&state.playback),
            state.db.clone(),
            id,
        ));
        #[cfg(not(unix))]
        {
            drop(id);
            tracing::info!("Discord presence isn't available on this platform yet");
        }
    }
    #[cfg(feature = "nrs")]
    local.spawn_local(nrs_bridge::export_listening_loop(Arc::clone(&state)));
    local
        .run_until(async move {
            loop {
                let (stream, _) = listener.accept().await?;
                let state = Arc::clone(&state);
                tokio::task::spawn_local(async move {
                    let io = TokioIo::new(stream);
                    if let Err(e) = http1::Builder::new()
                        .serve_connection(
                            io,
                            service_fn(move |req| handle(Arc::clone(&state), req)),
                        )
                        .await
                    {
                        tracing::error!("connection error: {e}");
                    }
                });
            }
            #[allow(unreachable_code)]
            Ok::<(), anyhow::Error>(())
        })
        .await
}
