//! `edge`: the always-on player server (docs/plan-edge-server.md).
//!
//! It serves the same player as `server` (`musiclib_rs::player::library`),
//! from a player-only SQLite snapshot that the PC refreshes, so music plays
//! while the PC is off. It never imports, curates or talks to NRS: the PC
//! is the ground truth. The user's basic edits (plays, playlists, preferred
//! editions and sources, source privacy, recommendation profiles) apply to
//! the copy at once and wait in the outbox (`player::outbox`) for the PC.
//!
//! Its data directory holds:
//!
//! - `staging.db`: the PC's compact export (`scripts/edge-snapshot.sql`)
//!   (`sqlite3_rsync` over SSH). Never served.
//! - `library-<n>.db`: the copy being served: the staging DB as of the last
//!   swap, plus the edits made since.
//! - `edge.db`: the outbox, the Last.fm queue, and which copy is current.
//! - `lastfm.json`: optional Last.fm credentials, local to this edge.
//! - `playback.json`, `recommend_profiles.json`, `nrs-pool.json`: the
//!   playback session, the profiles, and the PC's NRS pool as of the swap.
//!
//! The PC's sync (`scripts/edge-sync.py`) calls:
//!
//! - `GET /api/edge/ops`: `{"epoch", "ops"}`, the outbox.
//! - `POST /api/edge/swap` `{"snapshot_id", "nrs_pool"?, "recommend_profiles"?}`, after
//!   refreshing `staging.db`: copies it into a new `library-<n>.db`,
//!   applies the ops the PC hasn't settled yet (`edge_op_applied` in the
//!   copy says which it has), and serves that. Ops it has settled leave the
//!   outbox.
//! - `GET /api/edge/status`.

#![allow(clippy::result_large_err)]

mod discord;
mod relay;
mod spotify_stream;

use std::{
    convert::Infallible,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::Context as _;
use bytes::Bytes;
use clap::Parser;
use http_body_util::{BodyExt as _, StreamBody};
use hyper::{
    Method, Request, Response, StatusCode, body::Frame, body::Incoming, server::conn::http1,
    service::service_fn,
};
use hyper_util::rt::TokioIo;
use musiclib_rs::{
    musicdb::MusicDb,
    player::{
        Core, lastfm, library,
        ops::{self, EdgeWriter, Mode, Op, Outcome, Writer},
        outbox::Outbox,
        playback::PlaybackHub,
        pool::Familiar,
        recommend_profiles::Store,
        respond::{self, HyperResponse, PING},
        spotify_auth, spotify_radio, youtube, youtube_radio,
    },
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::task::JoinHandle;
use tracing::{info, warn};

const SNAPSHOT_VERSION: i64 = 1;

type BoxError = Box<dyn std::error::Error + Send + Sync>;

#[derive(Parser, Debug)]
#[command(
    version,
    about = "Always-on musiclib player, serving a compact player snapshot"
)]
struct Args {
    /// Listen address. Put it behind `tailscale serve` (or another
    /// authenticating proxy): the player has no login of its own.
    #[arg(long, default_value = "127.0.0.1:4610")]
    listen: String,
    /// Data directory (see the module docs). Defaults to
    /// `<data_dir>/edge`.
    #[arg(long)]
    data_dir: Option<PathBuf>,
}

/// The library copy being served, and what it came from.
struct Served {
    core: Arc<Core>,
    file: PathBuf,
    /// Unix seconds.
    swapped_at: i64,
    watermark: i64,
    /// Background tasks bound to this copy's DB, stopped when it's replaced.
    tasks: Vec<JoinHandle<()>>,
}

struct Edge {
    discord: discord::Discord,
    spotify: spotify_auth::SpotifyAuth,
    dir: PathBuf,
    writer: Arc<EdgeWriter>,
    scrobbles: MusicDb,
    playback: Arc<PlaybackHub>,
    profiles: Arc<Store>,
    familiar: Arc<RwLock<Option<Arc<Familiar>>>>,
    pool_doc: RwLock<Option<Value>>,
    served: RwLock<Option<Served>>,
    /// One swap at a time.
    swapping: tokio::sync::Mutex<()>,
    /// Phones relaying the YouTube helper's requests.
    relay: Arc<relay::Broker>,
    /// Streams Spotify tracks from the local Soloist daemon into ExoPlayer.
    spotify_stream: Arc<spotify_stream::Streamer>,
}

/// Where a request came from, for routes that only answer this machine.
#[derive(Clone, Copy)]
struct Peer(SocketAddr);

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

impl Edge {
    fn outbox(&self) -> &Outbox {
        &self.writer.outbox
    }

    fn core(&self) -> Option<Arc<Core>> {
        self.served
            .read()
            .expect("served lock")
            .as_ref()
            .map(|s| Arc::clone(&s.core))
    }

    fn staging(&self) -> PathBuf {
        self.dir.join("staging.db")
    }

    async fn open_core(&self, file: &Path) -> anyhow::Result<Arc<Core>> {
        let db = MusicDb::open_edge(&format!("sqlite://{}?mode=rw", file.display()))
            .await
            .with_context(|| format!("opening {}", file.display()))?;
        db.ensure_edge_credits().await?;
        let mut core = Core::new(
            db,
            Arc::clone(&self.playback),
            Arc::clone(&self.profiles),
            Writer::Edge(Arc::clone(&self.writer)),
        );
        core.familiar = Arc::clone(&self.familiar);
        Ok(Arc::new(core))
    }

    /// Serves `core` (from `file`), stopping the previous copy's tasks and
    /// deleting its file. Call with the outbox's write lock held.
    fn serve(
        &self,
        core: Arc<Core>,
        file: PathBuf,
        watermark: i64,
        swapped_at: i64,
    ) -> anyhow::Result<()> {
        self.writer.set_current(&core);
        let tasks = spawn_db_tasks(&core);
        let previous = self.served.write().expect("served lock").replace(Served {
            core,
            file: file.clone(),
            swapped_at,
            watermark,
            tasks,
        });
        self.outbox().set_meta(
            "current",
            &file.file_name().unwrap_or_default().to_string_lossy(),
        )?;
        self.outbox()
            .set_meta("watermark", &watermark.to_string())?;
        self.outbox()
            .set_meta("swapped_at", &swapped_at.to_string())?;
        if let Some(previous) = previous {
            for task in previous.tasks {
                task.abort();
            }
            if previous.file != file {
                // Requests still holding the old `Core` finish on it; the
                // file goes once its last connection closes.
                remove_db(&previous.file);
            }
        }
        Ok(())
    }

    /// Only resume the last published file. During upgrade this can still
    /// be the old full library. Staging may be stale or only partly uploaded.
    async fn start(self: &Arc<Self>) -> anyhow::Result<()> {
        if let Some(name) = self.outbox().get_meta("current")? {
            let file = self.dir.join(name);
            if file.exists() {
                let core = self.open_core(&file).await?;
                let meta = |key| -> anyhow::Result<i64> {
                    Ok(self
                        .outbox()
                        .get_meta(key)?
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(0))
                };
                let (watermark, swapped_at) = (meta("watermark")?, meta("swapped_at")?);
                let _held = self.outbox().write_lock().await;
                self.serve(core, file.clone(), watermark, swapped_at)?;
                info!("serving {}", file.display());
                return Ok(());
            }
        }
        warn!("no published library yet: run edge-sync on the PC");
        Ok(())
    }

    /// Serves a fresh copy of the staging DB with the outbox's unsettled
    /// ops applied (see the module docs).
    async fn swap(
        self: &Arc<Self>,
        snapshot_id: String,
        pool: Option<Value>,
        profiles: Option<Value>,
    ) -> anyhow::Result<Value> {
        let _one = self.swapping.lock().await;
        let staging = self.staging();
        anyhow::ensure!(staging.exists(), "no staging DB at {}", staging.display());
        let file = self.dir.join(format!(
            "library-{}.db",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_millis())
        ));
        let started = std::time::Instant::now();
        {
            let (from, to) = (staging.clone(), file.clone());
            tokio::task::spawn_blocking(move || {
                let result = copy_db(&from, &to, &snapshot_id);
                if result.is_err() {
                    remove_db(&to);
                }
                result
            })
            .await??;
        }
        let core = match self.open_core(&file).await {
            Ok(core) => core,
            Err(e) => {
                remove_db(&file);
                return Err(e);
            }
        };
        if let Some(doc) = &pool {
            self.set_pool(doc.clone());
        }

        // From here until it's served, no edit may land on the old copy
        // unseen by the replay below.
        let _held = self.outbox().write_lock().await;
        if let Some(doc) = &profiles {
            self.profiles.replace(doc).await?;
        }
        let watermark = core.db.edge_watermark(self.outbox().epoch()).await?;
        let pending = self.outbox().after(watermark)?;
        let mut failed = Vec::new();
        for record in &pending {
            match ops::apply(&core, &record.op, Mode::EdgeRebuild).await {
                Ok(Outcome::Conflict(_) | Outcome::NotFound) | Err(_) => failed.push(record.seq),
                Ok(_) => {}
            }
        }
        if !failed.is_empty() {
            // They stay in the outbox: the PC decides what becomes of them.
            warn!(
                "{} pending edit(s) didn't apply to the new copy: {failed:?}",
                failed.len()
            );
        }
        let dropped = self.outbox().drop_through(watermark)?;
        core.playback.repoint_merged(&core.db).await;
        self.serve(Arc::clone(&core), file, watermark, now())?;
        let summary = json!({
            "watermark": watermark,
            "settled": dropped,
            "pending": pending.len(),
            "pending_failed": failed,
            "seconds": started.elapsed().as_secs_f64(),
        });
        info!("swapped in a new library copy: {summary}");
        Ok(summary)
    }

    fn set_pool(&self, doc: Value) {
        match Familiar::from_pool_json(&doc) {
            Ok(familiar) => {
                *self.familiar.write().expect("familiar lock") = Some(Arc::new(familiar));
            }
            Err(e) => warn!("couldn't read the NRS pool: {e:#}"),
        }
        let path = self.dir.join("nrs-pool.json");
        if let Err(e) = std::fs::write(&path, doc.to_string()) {
            warn!("couldn't save {}: {e}", path.display());
        }
        *self.pool_doc.write().expect("pool lock") = Some(doc);
    }

    fn status(&self) -> Value {
        let served = self.served.read().expect("served lock");
        json!({
            "server": "edge",
            "discord_sdk": self.discord.available(),
            "spotify_stream": self.spotify_stream.available(),
            "snapshot_version": SNAPSHOT_VERSION,
            "ingest": false,
            "curation": false,
            "nrs": false,
            "epoch": self.outbox().epoch(),
            "pending_ops": self.outbox().pending().ok(),
            "snapshot": served.as_ref().map(|s| json!({
                "file": s.file.file_name().map(|n| n.to_string_lossy().into_owned()),
                "swapped_at": s.swapped_at,
                "watermark": s.watermark,
            })),
        })
    }
}

/// Pin validation and backup to the same read transaction, including WAL
/// pages. sqlite3_rsync can exit successfully without updating staging.
/// Copy pages directly: rebuilding every index on the VPS is expensive.
fn copy_db(from: &Path, to: &Path, expected: &str) -> anyhow::Result<()> {
    let mut conn = rusqlite::Connection::open_with_flags(
        from,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("opening {}", from.display()))?;
    let tx = conn.transaction()?;
    let app: i64 = tx.query_row("PRAGMA application_id", [], |r| r.get(0))?;
    let version: i64 = tx.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    anyhow::ensure!(
        app == 0x4d4c4544 && version == SNAPSHOT_VERSION,
        "staging is not an edge v{SNAPSHOT_VERSION} snapshot"
    );
    let id: String = tx.query_row("SELECT id FROM edge_snapshot", [], |r| r.get(0))?;
    anyhow::ensure!(id == expected, "staging does not match this upload");
    tx.backup(rusqlite::DatabaseName::Main, to, None)
        .with_context(|| format!("copying {} to {}", from.display(), to.display()))?;
    Ok(())
}

fn remove_db(file: &Path) {
    for suffix in ["", "-wal", "-shm"] {
        let mut name = file.as_os_str().to_owned();
        name.push(suffix);
        let _ = std::fs::remove_file(PathBuf::from(name));
    }
}

/// The loops the PC server also runs over its DB: keeping `display_group`
/// current (the edits here don't change it, but a copy may arrive stale),
/// and filling the playback session's titles and artist lines.
fn spawn_db_tasks(core: &Arc<Core>) -> Vec<JoinHandle<()>> {
    let db = core.db.clone();
    let groups = tokio::task::spawn_local(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(5));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            if let Err(e) = db.refresh_display_groups().await {
                warn!("refreshing display groups failed: {e}");
            }
        }
    });
    let titles =
        tokio::task::spawn_local(Arc::clone(&core.playback).fill_missing_titles(core.db.clone()));
    let artists = tokio::task::spawn_local(Arc::clone(&core.playback).artist_loop(core.db.clone()));
    vec![groups, titles, artists]
}

#[derive(Deserialize)]
struct SwapBody {
    snapshot_id: String,
    #[serde(default)]
    nrs_pool: Option<Value>,
    #[serde(default)]
    recommend_profiles: Option<Value>,
}

fn unavailable() -> HyperResponse {
    respond::error(
        StatusCode::SERVICE_UNAVAILABLE,
        "no_library",
        "this edge server has no library yet: run the PC's sync",
    )
}

/// The jobs feed, with no jobs: nothing runs here.
fn empty_jobs_feed() -> HyperResponse {
    let first = Bytes::from(format!(
        "retry: 2000\ndata: {}\n\n",
        json!({ "type": "snapshot", "running": [] })
    ));
    let stream = futures::stream::unfold(Some(first), |first| async move {
        match first {
            Some(chunk) => Some((chunk, None)),
            None => {
                tokio::time::sleep(Duration::from_secs(15)).await;
                Some((Bytes::from_static(PING), None))
            }
        }
    });
    let body = StreamBody::new(futures::StreamExt::map(stream, |b| {
        Ok::<_, Infallible>(Frame::data(b))
    }));
    Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "text/event-stream")
        .header("Cache-Control", "no-cache")
        .header("X-Accel-Buffering", "no")
        .body(body.boxed_unsync())
        .expect("response builder")
}

/// The edge's own routes; `None` for the shared player's.
async fn edge_route(
    edge: &Arc<Edge>,
    core: Option<&Arc<Core>>,
    method: &Method,
    path: &str,
    body: &Bytes,
) -> Option<HyperResponse> {
    let get = *method == Method::GET;
    let response = match path {
        "/api/edge/status" | "/api/capabilities" if get => {
            respond::json(StatusCode::OK, edge.status())
        }
        "/api/edge/ops" if get => match edge.outbox().after(0) {
            Ok(ops) => respond::json(
                StatusCode::OK,
                json!({ "epoch": edge.outbox().epoch(), "ops": ops, "snapshot_version": SNAPSHOT_VERSION }),
            ),
            Err(e) => respond::error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                &format!("{e:#}"),
            ),
        },
        "/api/edge/swap" if *method == Method::POST => {
            let req: SwapBody = match serde_json::from_slice(body) {
                Ok(r) => r,
                Err(e) => {
                    return Some(respond::error(
                        StatusCode::BAD_REQUEST,
                        "invalid_input",
                        &e.to_string(),
                    ));
                }
            };
            // Keep the swap lock through publication if the HTTP client disconnects.
            let edge = Arc::clone(edge);
            let swap = tokio::task::spawn_local(async move {
                edge.swap(req.snapshot_id, req.nrs_pool, req.recommend_profiles)
                    .await
            });
            match swap.await.unwrap_or_else(|err| Err(err.into())) {
                Ok(summary) => respond::json(StatusCode::OK, summary),
                Err(e) => {
                    warn!("swap failed: {e:#}");
                    respond::error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "swap_failed",
                        &format!("{e:#}"),
                    )
                }
            }
        }
        "/api/library/nrs-pool" if get => {
            let doc = edge.pool_doc.read().expect("pool lock").clone();
            match doc {
                Some(pool) => respond::json(
                    StatusCode::OK,
                    json!({ "available": true, "nrs_url": null, "frozen": true, "pool": pool }),
                ),
                None => respond::json(
                    StatusCode::OK,
                    json!({ "available": false, "nrs_url": null, "error": "no NRS pool came with the snapshot" }),
                ),
            }
        }
        // A score from the drawer, for the PC to send to NRS. (The drawer
        // only offers scoring when `/api/nrs/status` answers, which it
        // doesn't here.)
        "/api/nrs/score" if *method == Method::POST => {
            let Some(core) = core else {
                return Some(unavailable());
            };
            let request: Value = match serde_json::from_slice(body) {
                Ok(v) => v,
                Err(e) => {
                    return Some(respond::error(
                        StatusCode::BAD_REQUEST,
                        "invalid_input",
                        &e.to_string(),
                    ));
                }
            };
            match core.submit(Op::NrsScore { request }).await {
                Ok(_) => respond::json(StatusCode::ACCEPTED, json!({ "queued": true })),
                Err(e) => respond::op_error(e),
            }
        }
        youtube::PATH if get => {
            let core = core?;
            respond::json(StatusCode::OK, youtube::mode(core).await.on_edge().answer())
        }
        _ if lastfm::handles(path) => {
            lastfm::route(
                &edge.writer.lastfm,
                &edge.scrobbles,
                method,
                path,
                body.clone(),
            )
            .await
        }
        "/api/jobs" if get => {
            respond::json(StatusCode::OK, json!({ "running": [], "finished": [] }))
        }
        "/api/jobs/events" if get => empty_jobs_feed(),
        _ => return None,
    };
    Some(response)
}

async fn handle(edge: Arc<Edge>, req: Request<Incoming>) -> Result<HyperResponse, BoxError> {
    // The hosted PWA's origin (`MUSICLIB_CORS_ORIGINS`): answer its
    // preflights here, and let it read every other response.
    let origin = respond::cors::origin_if_allowed(req.headers());
    if let Some(origin) = &origin {
        if req.method() == hyper::Method::OPTIONS {
            return Ok(respond::cors::preflight(req.headers(), origin.clone()));
        }
    }
    let wire = respond::WireRequest::of(&req);
    let response = route_request(edge, req).await?;
    let mut response = respond::on_the_wire(&wire, response).await;
    if let Some(origin) = origin {
        respond::cors::apply(&mut response, origin);
    }
    Ok(response)
}

async fn route_request(edge: Arc<Edge>, req: Request<Incoming>) -> Result<HyperResponse, BoxError> {
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let query = req.uri().query().unwrap_or("").to_string();
    let peer = req.extensions().get::<Peer>().map(|p| p.0);
    let (parts, incoming) = req.into_parts();
    let body = incoming.collect().await?.to_bytes();
    if relay::handles(&path) {
        let local = relay::is_local(peer, &parts.headers);
        return Ok(relay::route(&edge.relay, &method, &path, &query, local, &body).await);
    }
    if spotify_stream::handles(&path) {
        return Ok(edge.spotify_stream.route(&method, &path, &query).await);
    }
    if spotify_auth::handles(&path) {
        // The edge never had browser-held logins. Only accept a fresh PKCE
        // connection here, and require a same-origin fetch for sensitive routes.
        if path == "/api/spotify/import" {
            return Ok(respond::not_found());
        }
        if path != "/api/spotify/status"
            && !parts
                .headers
                .get("x-musiclib-spotify")
                .is_some_and(|v| v == "1")
        {
            return Ok(respond::error(
                StatusCode::FORBIDDEN,
                "spotify",
                "Use the Spotify panel in the player.",
            ));
        }
        return Ok(spotify_auth::route(&edge.spotify, &method, &path, body).await);
    }
    if path.starts_with("/api/discord/") {
        return Ok(edge
            .discord
            .route(&method, &path, &query, &parts.headers, &body)
            .await);
    }
    let core = edge.core();
    if let Some(response) = edge_route(&edge, core.as_ref(), &method, &path, &body).await {
        return Ok(response);
    }
    let Some(core) = core else {
        return Ok(unavailable());
    };
    if let Some(response) = player_route(&core, &method, &path, &query, &body).await {
        return Ok(response);
    }
    // Spotify radio, read from the Soloist daemon beside the edge: matched
    // to this snapshot only, never imported (the PC does that).
    if path == spotify_radio::PATH && spotify_radio::configured() {
        return Ok(spotify_radio::route_matching_only(&core.db, &method, &body).await);
    }
    // YouTube radios, read through the helper beside the edge (its requests
    // leave from a phone, see `relay`): matched to this snapshot only.
    if let Some(flavor) = youtube_radio::Flavor::of(&path) {
        if youtube_radio::configured() {
            return Ok(youtube_radio::route_matching_only(&core.db, flavor, &method, &body).await);
        }
    }
    Ok(unanswered(&path))
}

/// The routes shared with the PC's server.
async fn player_route(
    core: &Core,
    method: &Method,
    path: &str,
    query: &str,
    body: &Bytes,
) -> Option<HyperResponse> {
    library::route(core, method, path, query, body.clone(), |_| {}).await
}

/// The answer to what no route here handles.
fn unanswered(path: &str) -> HyperResponse {
    // The NRS drawer reads a 404 from `/api/nrs/*` as "no NRS here" and
    // hides itself. Anything else the PC's server answers (importing, jobs,
    // curation, finding sources, account logins, radio imports) says
    // where it happens instead of looking broken.
    if path.starts_with("/api/") && !path.starts_with("/api/nrs/") {
        return respond::error(
            StatusCode::CONFLICT,
            "pc_only",
            "This happens on the PC: this is the always-on copy of the library, for listening.",
        );
    }
    respond::not_found()
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn,edge=info")),
        )
        .init();
    let args = Args::parse();
    let dir = args
        .data_dir
        .unwrap_or_else(|| musiclib_rs::app_dirs::data_dir().join("edge"));
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let edge_db = dir.join("edge.db");
    let outbox = Arc::new(Outbox::open(&edge_db)?);
    let scrobbles = MusicDb::open_edge(&format!("sqlite://{}?mode=rw", edge_db.display())).await?;
    let pool_doc: Option<Value> = std::fs::read(dir.join("nrs-pool.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok());
    let edge = Arc::new(Edge {
        discord: discord::Discord::load(&dir),
        spotify: spotify_auth::SpotifyAuth::load(dir.join("spotify.json")),
        writer: Arc::new(EdgeWriter::new(
            outbox,
            lastfm::LastFm::load(dir.join("lastfm.json")),
        )),
        scrobbles,
        playback: PlaybackHub::load(dir.join("playback.json")),
        profiles: Arc::new(Store::new(dir.join("recommend_profiles.json"))),
        familiar: Arc::default(),
        pool_doc: RwLock::new(None),
        served: RwLock::new(None),
        swapping: tokio::sync::Mutex::new(()),
        relay: Arc::default(),
        spotify_stream: Arc::new(spotify_stream::Streamer::from_env()),
        dir,
    });
    if let Some(doc) = pool_doc {
        edge.set_pool(doc);
    }

    let addr: SocketAddr = args.listen.parse()?;
    let listener = tokio::net::TcpListener::bind(addr).await?;
    info!("edge listening on {addr} (data in {})", edge.dir.display());

    let local = tokio::task::LocalSet::new();
    local
        .run_until(async move {
            edge.start().await?;
            if edge.discord.available() {
                tokio::task::spawn_local(discord::Discord::run(Arc::clone(&edge)));
            }
            let worker = Arc::clone(&edge);
            tokio::task::spawn_local(async move {
                worker
                    .writer
                    .lastfm
                    .run(&worker.scrobbles, &worker.playback, Some(&worker.writer))
                    .await;
            });
            tokio::task::spawn_local(Arc::clone(&edge.playback).persist_loop());
            loop {
                let (stream, peer) = listener.accept().await?;
                let edge = Arc::clone(&edge);
                tokio::task::spawn_local(async move {
                    let io = TokioIo::new(stream);
                    if let Err(e) = http1::Builder::new()
                        .serve_connection(
                            io,
                            service_fn(move |mut req| {
                                req.extensions_mut().insert(Peer(peer));
                                handle(Arc::clone(&edge), req)
                            }),
                        )
                        .await
                    {
                        tracing::debug!("connection error: {e}");
                    }
                });
            }
            #[allow(unreachable_code)]
            Ok::<(), anyhow::Error>(())
        })
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Credits are edited on the PC: reading them works here, every edit
    /// route says where it happens.
    #[tokio::test]
    async fn credit_edits_are_pc_only() {
        let dir = tempfile::tempdir().unwrap();
        let core = Core::new(
            MusicDb::new("sqlite::memory:").await.unwrap(),
            PlaybackHub::load(dir.path().join("playback.json")),
            Arc::new(Store::new(dir.path().join("recommend_profiles.json"))),
            Writer::Direct,
        );
        let body = Bytes::new();
        let credits = player_route(&core, &Method::GET, "/api/entries/1/credits", "", &body).await;
        assert_eq!(credits.unwrap().status(), StatusCode::OK);
        for (method, path) in [
            (Method::GET, "/api/entries/1/credits/edits"),
            (Method::POST, "/api/entries/1/credits/hide"),
            (Method::POST, "/api/entries/1/credits/add"),
            (Method::POST, "/api/entries/1/credits/remove"),
        ] {
            assert!(
                player_route(&core, &method, path, "", &body)
                    .await
                    .is_none()
            );
            let refused = unanswered(path);
            assert_eq!(refused.status(), StatusCode::CONFLICT);
            let body = refused.into_body().collect().await.unwrap().to_bytes();
            let body: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(body["code"], "pc_only", "{path}");
        }
    }
}
