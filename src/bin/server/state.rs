#[cfg(feature = "nrs")]
use std::path::PathBuf;
#[cfg(feature = "nrs")]
use std::sync::Mutex;
use std::sync::{Arc, atomic::AtomicBool};

use musiclib_rs::{
    http::{HttpClient, quota::QuotaLedger},
    pipeline::softmatch::SoftMatchConfig,
    providers::{
        FetchProvider,
        registry::RegistryConfig,
        types::{EntryFetchOptionsPool, OptionsId},
    },
};
use sea_orm::DatabaseConnection;

use crate::jobs::JobManager;

/// Shared server state, handed to every request handler behind one `Arc`.
/// Both route groups (`store_protocol`, `player`) read from the same
/// `MusicDb`/provider set so there's exactly one process writing to
/// `musiclib.db`.
pub struct AppState {
    /// The library DB, playback session and settings the player shares
    /// with the edge server (`musiclib_rs::player`). `AppState` derefs to it,
    /// so `state.db` and `state.playback` read as before.
    #[cfg(feature = "player")]
    pub core: musiclib_rs::player::Core,
    #[cfg(not(feature = "player"))]
    pub db: musiclib_rs::musicdb::MusicDb,
    /// Built over a listing store that serves snapshots (`ListingMode::Cached`):
    /// an ingest sees what the last update saw. A job that refreshes
    /// listings (an update, an ingest asking to) builds its own from
    /// `registry` and `http`, over a store in refresh mode.
    pub providers: Arc<Vec<Arc<dyn FetchProvider>>>,
    pub registry: Arc<RegistryConfig>,
    /// The HTTP cache DB: listing snapshots and the YouTube quota ledger.
    pub listing_db: DatabaseConnection,
    pub ledger: Arc<QuotaLedger>,
    /// Set while the library update runs; only one runs at a time.
    pub updating: AtomicBool,
    /// Fetch options used by the store-protocol `ingest` job, and by the
    /// player UI's `/api/ingest` when the request doesn't name a preset.
    /// Named presets the import form can choose *instead* are resolved
    /// fresh per request by `fetch_options::list`/`resolve` — not stored
    /// here — so new preset files show up without a server restart; see
    /// that module's doc comment.
    pub pool: Arc<EntryFetchOptionsPool>,
    pub root_id: OptionsId,
    /// `None` disables online soft-dedup after an ingest (no
    /// `<config_dir>/match.rhai`), matching the `import` CLI's behavior.
    pub soft_cfg: Option<SoftMatchConfig>,
    pub jobs: Arc<JobManager>,
    /// The shared client every provider was built with. A job counts its
    /// own requests over it with `http::usage` (see
    /// `ingest_progress::JobProgressSink`).
    pub http: Arc<dyn HttpClient>,
    /// The NRS app the player's extension talks to (see `nrs_pool`,
    /// `nrs_bridge`).
    #[cfg(feature = "nrs")]
    pub nrs_url: String,
    /// Where browsers reach the NRS app: the base of the links the bridge
    /// hands out (`nrs_url` unless configured otherwise).
    #[cfg(feature = "nrs")]
    pub nrs_public_url: String,
    /// Optional read-only path to the rebalance tool's `state.sqlite` holding
    /// frozen score anchor ladders (`anchor_version`, `item`).
    #[cfg(feature = "nrs")]
    pub nrs_anchors_db: Option<PathBuf>,
    #[cfg(feature = "nrs")]
    pub nrs_pool: Mutex<Option<Arc<crate::nrs_pool::NrsPool>>>,
    #[cfg(feature = "nrs")]
    pub nrs_bridge: crate::nrs_bridge::BridgeState,
    /// The order of the "Maybe the same?" list.
    #[cfg(feature = "player")]
    pub maybe_same: musiclib_rs::player::maybe_same::Order,
    /// The player's Spotify login, shared by every device — see
    /// `spotify_auth`.
    #[cfg(feature = "player")]
    pub spotify: crate::spotify_auth::SpotifyAuth,
    #[cfg(feature = "player")]
    pub lastfm: crate::lastfm::LastFm,
}

#[cfg(feature = "player")]
impl std::ops::Deref for AppState {
    type Target = musiclib_rs::player::Core;

    fn deref(&self) -> &Self::Target {
        &self.core
    }
}
