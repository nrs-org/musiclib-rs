use std::sync::Arc;

use http::HeaderValue;
use serde::Deserialize;
use tracing::{debug, warn};

use crate::{
    http::HttpClient,
    providers::{
        CanonicalizeProvider, FetchProvider,
        backends::{
            anisongdb, discogs, local, musicbrainz, nicovideo, soundcloud, spotify, vocadb,
            youtube_api,
        },
        listing::{ListingMode, ListingStore},
        std_values::StandardProviderKeys,
        types::{CanonicalizeResult, Error},
    },
};

/// A credential value — either a literal string or a reference to an environment variable.
///
/// YAML examples:
/// ```yaml
/// api_key: "literal-value"
/// api_key: { env: "MY_ENV_VAR" }
/// ```
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum Credential {
    Value(String),
    Env { env: String },
}

impl Credential {
    fn from_env(var: &str) -> Self {
        Self::Env {
            env: var.to_owned(),
        }
    }

    pub fn resolve(&self) -> Option<String> {
        match self {
            Self::Value(v) => Some(v.clone()),
            Self::Env { env } => std::env::var(env).ok(),
        }
    }
}

// ── Per-backend configs ───────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct YoutubeApiConfig {
    #[serde(default = "YoutubeApiConfig::default_api_key")]
    pub api_key: Credential,
    #[serde(default = "YoutubeApiConfig::default_ytmusicapi_url")]
    pub ytmusicapi_server_url: Option<Credential>,
}

impl YoutubeApiConfig {
    fn default_api_key() -> Credential {
        Credential::from_env("YOUTUBE_API_KEY")
    }
    fn default_ytmusicapi_url() -> Option<Credential> {
        Some(Credential::from_env("YTMUSICAPI_SERVER_URL"))
    }
}

impl Default for YoutubeApiConfig {
    fn default() -> Self {
        Self {
            api_key: Self::default_api_key(),
            ytmusicapi_server_url: Self::default_ytmusicapi_url(),
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct SpotifyConfig {
    #[serde(default = "SpotifyConfig::default_client_id")]
    pub client_id: Credential,
    #[serde(default = "SpotifyConfig::default_client_secret")]
    pub client_secret: Credential,
}

impl SpotifyConfig {
    fn default_client_id() -> Credential {
        Credential::from_env("SPOTIFY_CLIENT_ID")
    }
    fn default_client_secret() -> Credential {
        Credential::from_env("SPOTIFY_CLIENT_SECRET")
    }
}

impl Default for SpotifyConfig {
    fn default() -> Self {
        Self {
            client_id: Self::default_client_id(),
            client_secret: Self::default_client_secret(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct MusicBrainzConfig {
    #[serde(default = "MusicBrainzConfig::default_token")]
    pub token: Option<Credential>,
    /// Override the MusicBrainz API base URL (e.g. for a self-hosted server).
    /// Defaults to the `MUSICBRAINZ_BASE_URL` env var; falls back to the
    /// public musicbrainz.org endpoint when unset.
    #[serde(default = "MusicBrainzConfig::default_base_url")]
    pub base_url: Option<Credential>,
    /// Path to a local `mb_mirror.db` SQLite file produced by `mb_extract_urls`
    /// / `mb_sync_replication`. When set, `lookup_url` skips the network call
    /// for URLs that are absent from the mirror. Defaults to the
    /// `MUSICBRAINZ_MIRROR_DB` env var.
    #[serde(default = "MusicBrainzConfig::default_mirror_db")]
    pub mirror_db: Option<Credential>,
    /// How to read a self-hosted server's replication sequence, so the mirror
    /// never gets ahead of it (`crate::mb_freshness`). Not needed for the
    /// public server.
    #[serde(default)]
    pub server_replication: Option<crate::mb_freshness::ServerReplication>,
    /// Base URL for the MusicBrainz full-export download server, used by
    /// `mb_extract_urls`. Defaults to `MUSICBRAINZ_DUMP_BASE_URL` env var;
    /// falls back to the public MetaBrainz server when unset.
    #[serde(default = "MusicBrainzConfig::default_dump_base_url")]
    pub dump_base_url: Option<Credential>,
    /// When `true` (the default), recording fetches include `releases+media+recordings`
    /// to collect all per-release track lengths. This makes duration comparison in
    /// softmatch more robust when cross-matching MB recordings against Discogs or
    /// other sources that report the track duration from a specific pressing.
    /// Set to `false` to use only the recording-level aggregate `length` field
    /// and avoid the larger API response.
    #[serde(default = "MusicBrainzConfig::default_fetch_release_durations")]
    pub fetch_release_durations: bool,
    /// When `true` (the default), a recording's `cover`/`remix`/arrangement
    /// relations (MB's `performance`-of-Work attributes and direct
    /// recording-recording relations) also fetch the *original* recording as
    /// a child, linked by a directed `entry_relation` row so both land in
    /// one switchable "edition" group. The `cover`/arrangement path costs an
    /// extra original-recording lookup per such relation encountered. Set
    /// to `false` to skip original discovery; performed works are still
    /// looked up for their writing credits and song grouping.
    #[serde(default = "MusicBrainzConfig::default_resolve_original_recordings")]
    pub resolve_original_recordings: bool,
}

impl MusicBrainzConfig {
    fn default_token() -> Option<Credential> {
        Some(Credential::from_env("MUSICBRAINZ_TOKEN"))
    }
    fn default_base_url() -> Option<Credential> {
        Some(Credential::from_env("MUSICBRAINZ_BASE_URL"))
    }
    fn default_mirror_db() -> Option<Credential> {
        Some(Credential::from_env("MUSICBRAINZ_MIRROR_DB"))
    }
    fn default_dump_base_url() -> Option<Credential> {
        Some(Credential::from_env("MUSICBRAINZ_DUMP_BASE_URL"))
    }
    fn default_fetch_release_durations() -> bool {
        true
    }
    fn default_resolve_original_recordings() -> bool {
        true
    }

    /// The API base URL in use, `None` for the public server's default.
    pub fn resolved_base_url(&self) -> Option<String> {
        self.base_url.as_ref().and_then(Credential::resolve)
    }

    /// The URL mirror in use: `mirror_db`, else `<data_dir>/mb_mirror.db` if
    /// it exists.
    pub fn mirror_db_path(&self) -> Option<std::path::PathBuf> {
        let default = crate::app_dirs::data_dir().join("mb_mirror.db");
        self.mirror_db
            .as_ref()
            .and_then(Credential::resolve)
            .map(std::path::PathBuf::from)
            .or_else(|| default.exists().then_some(default))
    }
}

impl Default for MusicBrainzConfig {
    fn default() -> Self {
        Self {
            token: Self::default_token(),
            base_url: Self::default_base_url(),
            mirror_db: Self::default_mirror_db(),
            server_replication: None,
            dump_base_url: Self::default_dump_base_url(),
            fetch_release_durations: Self::default_fetch_release_durations(),
            resolve_original_recordings: Self::default_resolve_original_recordings(),
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct DiscogsConfig {
    #[serde(default = "DiscogsConfig::default_token")]
    pub user_token: Option<Credential>,
    /// Override the Discogs API base URL (e.g. for a self-hosted
    /// lightweight-discogs server). Defaults to the `DISCOGS_BASE_URL` env var;
    /// falls back to `https://api.discogs.com` when unset.
    #[serde(default = "DiscogsConfig::default_base_url")]
    pub base_url: Option<Credential>,
}

impl DiscogsConfig {
    fn default_token() -> Option<Credential> {
        Some(Credential::from_env("DISCOGS_USER_TOKEN"))
    }
    fn default_base_url() -> Option<Credential> {
        Some(Credential::from_env("DISCOGS_BASE_URL"))
    }
}

impl Default for DiscogsConfig {
    fn default() -> Self {
        Self {
            user_token: Self::default_token(),
            base_url: Self::default_base_url(),
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct YtdlpConfig {
    #[serde(default = "YtdlpConfig::default_server_url")]
    pub server_url: Credential,
}

impl YtdlpConfig {
    fn default_server_url() -> Credential {
        Credential::from_env("YTDLP_SERVER_URL")
    }
}

impl Default for YtdlpConfig {
    fn default() -> Self {
        Self {
            server_url: Self::default_server_url(),
        }
    }
}

#[derive(Debug, Default, Deserialize)]
pub struct LocalConfig {
    /// Base directory for resolving relative `local://` paths. Defaults to CWD.
    pub base_dir: Option<std::path::PathBuf>,
}

/// VocaDB, UtaiteDB and TouhouDB, answered from the local copy that
/// `vocadb_update` keeps. Without that file the provider is left out.
#[derive(Debug, Deserialize)]
pub struct VocadbConfig {
    /// The copy. Defaults to the `VOCADB_MIRROR_DB` env var, else
    /// `<data_dir>/vocadb.db`.
    #[serde(default = "VocadbConfig::default_db")]
    pub db: Option<Credential>,
    /// Whether a cover, remix or arrangement also lists its original version,
    /// linked by a directed relation.
    #[serde(default = "VocadbConfig::default_resolve_original_recordings")]
    pub resolve_original_recordings: bool,
}

impl VocadbConfig {
    fn default_db() -> Option<Credential> {
        Some(Credential::from_env("VOCADB_MIRROR_DB"))
    }
    fn default_resolve_original_recordings() -> bool {
        true
    }

    pub fn db_path(&self) -> std::path::PathBuf {
        self.db.as_ref().and_then(Credential::resolve).map_or_else(
            || crate::app_dirs::data_dir().join("vocadb.db"),
            std::path::PathBuf::from,
        )
    }
}

impl Default for VocadbConfig {
    fn default() -> Self {
        Self {
            db: Self::default_db(),
            resolve_original_recordings: Self::default_resolve_original_recordings(),
        }
    }
}

/// AnisongDB, answered from the local copy that `anisongdb_update` keeps.
/// Without that file the provider is left out.
#[derive(Debug, Deserialize)]
pub struct AnisongdbConfig {
    /// The copy. Defaults to the `ANISONGDB_MIRROR_DB` env var, else
    /// `<data_dir>/anisongdb.db`.
    #[serde(default = "AnisongdbConfig::default_db")]
    pub db: Option<Credential>,
}

impl AnisongdbConfig {
    fn default_db() -> Option<Credential> {
        Some(Credential::from_env("ANISONGDB_MIRROR_DB"))
    }

    pub fn db_path(&self) -> std::path::PathBuf {
        self.db.as_ref().and_then(Credential::resolve).map_or_else(
            || crate::app_dirs::data_dir().join("anisongdb.db"),
            std::path::PathBuf::from,
        )
    }
}

impl Default for AnisongdbConfig {
    fn default() -> Self {
        Self {
            db: Self::default_db(),
        }
    }
}

// ── Registry config ───────────────────────────────────────────────────────────

/// Top-level provider registry config.
///
/// Each backend is `Option<Config>` — set to `~` (null) to disable. Omitting a
/// backend entirely uses the default config, which reads credentials from the
/// standard environment variables (compatible with a `.env` file).
///
/// Example YAML:
/// ```yaml
/// youtube_api:
///   api_key: { env: "YOUTUBE_API_KEY" }
///   ytmusicapi_server_url: "http://localhost:8080"
///
/// spotify:
///   client_id: { env: "SPOTIFY_CLIENT_ID" }
///   client_secret: { env: "SPOTIFY_CLIENT_SECRET" }
///
/// musicbrainz:
///   token: { env: "MUSICBRAINZ_TOKEN" }
///
/// discogs: ~      # disabled
/// local: false
///
/// # Per-kind override of `import --refresh` (see `providers::listing`).
/// listings:
///   youtube:playlist_items: cached   # never refresh playlists' items
/// ```
#[derive(Debug, Deserialize)]
#[serde(default)]
pub struct RegistryConfig {
    pub youtube_api: Option<YoutubeApiConfig>,
    pub spotify: Option<SpotifyConfig>,
    pub musicbrainz: Option<MusicBrainzConfig>,
    pub discogs: Option<DiscogsConfig>,
    pub soundcloud: Option<YtdlpConfig>,
    pub nicovideo: Option<YtdlpConfig>,
    pub local: Option<LocalConfig>,
    pub vocadb: Option<VocadbConfig>,
    pub anisongdb: Option<AnisongdbConfig>,
    /// Listing mode per listing kind, overriding the run's mode.
    pub listings: std::collections::HashMap<String, ListingMode>,
}

impl RegistryConfig {
    /// The ytmusicapi helper's URL, when YouTube is configured with one.
    pub fn ytmusicapi_url(&self) -> Option<String> {
        self.youtube_api
            .as_ref()?
            .ytmusicapi_server_url
            .as_ref()?
            .resolve()
    }
}

impl Default for RegistryConfig {
    fn default() -> Self {
        Self {
            youtube_api: Some(YoutubeApiConfig::default()),
            spotify: Some(SpotifyConfig::default()),
            musicbrainz: Some(MusicBrainzConfig::default()),
            discogs: Some(DiscogsConfig::default()),
            soundcloud: Some(YtdlpConfig::default()),
            nicovideo: Some(YtdlpConfig::default()),
            local: Some(LocalConfig::default()),
            vocadb: Some(VocadbConfig::default()),
            anisongdb: Some(AnisongdbConfig::default()),
            listings: Default::default(),
        }
    }
}

impl RegistryConfig {
    /// `explicit` (must exist), else `<config_dir>/providers.yaml` if it
    /// exists, else the defaults.
    pub fn load(explicit: Option<&std::path::Path>) -> anyhow::Result<Self> {
        use anyhow::Context as _;
        let default = crate::app_dirs::config_dir().join("providers.yaml");
        let path = match explicit {
            Some(p) => p.to_owned(),
            None if default.exists() => default,
            None => return Ok(Self::default()),
        };
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("reading {}", path.display()))?;
        serde_yaml_ng::from_str(&text).with_context(|| format!("parsing {}", path.display()))
    }
}

// ── Builder ───────────────────────────────────────────────────────────────────

fn skip_missing(name: &str, msg: &str) {
    warn!("[registry] skipping {name}: missing credentials ({msg})");
}

/// Build the list of enabled providers from `config`, sharing a single HTTP client
/// across all backends.
pub fn build_providers(
    config: &RegistryConfig,
    http: Arc<dyn HttpClient>,
) -> Result<Vec<Arc<dyn FetchProvider>>, Error> {
    build_providers_with_listings(config, http, None)
}

/// `build_providers`, with growing listings served as snapshots from
/// `listings` (see `providers::listing`). Without a store, listings are walked
/// page by page through the HTTP cache.
pub fn build_providers_with_listings(
    config: &RegistryConfig,
    http: Arc<dyn HttpClient>,
    listings: Option<Arc<ListingStore>>,
) -> Result<Vec<Arc<dyn FetchProvider>>, Error> {
    let mut providers: Vec<Arc<dyn FetchProvider>> = Vec::new();

    if let Some(cfg) = &config.youtube_api {
        match cfg.api_key.resolve() {
            None => skip_missing("youtube_api", "api_key not set"),
            Some(key) => {
                let api_key = HeaderValue::from_str(&key)
                    .map_err(|e| Error::InvalidCredentials(format!("invalid api_key: {e}")))?;
                let mut provider =
                    youtube_api::Provider::from_client_and_key(Arc::clone(&http), api_key)?;
                if let Some(url_cred) = &cfg.ytmusicapi_server_url
                    && let Some(url) = url_cred.resolve()
                {
                    provider = provider.with_ytmusicapi_url(url);
                }
                if let Some(store) = &listings {
                    provider = provider.with_listings(Arc::clone(store));
                }
                providers.push(Arc::new(provider));
            }
        }
    }

    if let Some(cfg) = &config.spotify {
        match (cfg.client_id.resolve(), cfg.client_secret.resolve()) {
            (Some(id), Some(secret)) => {
                let mut provider =
                    spotify::Provider::new_with_http_client(Arc::clone(&http), &id, &secret);
                if let Some(store) = &listings {
                    provider = provider.with_listings(Arc::clone(store));
                }
                providers.push(Arc::new(provider));
            }
            _ => skip_missing("spotify", "client_id or client_secret not set"),
        }
    }

    if let Some(cfg) = &config.musicbrainz {
        let token = cfg.token.as_ref().and_then(|c| c.resolve());
        let base_url = cfg.base_url.as_ref().and_then(|c| c.resolve());
        let mut provider = musicbrainz::types::Provider::new_with_client_and_base_url(
            Arc::clone(&http),
            token,
            base_url,
        )?;
        if let Some(path) = cfg.mirror_db_path() {
            match rusqlite::Connection::open(&path) {
                Ok(conn) => {
                    provider = provider.with_mirror_db(Arc::new(std::sync::Mutex::new(conn)));
                }
                Err(e) => {
                    warn!("[registry] musicbrainz: could not open mirror_db {path:?}: {e}");
                }
            }
        } else {
            warn!(
                "[registry] musicbrainz: no mirror_db configured and {} not found; \
                 URL lookups will hit the network",
                crate::app_dirs::data_dir().join("mb_mirror.db").display()
            );
        }
        provider = provider.with_fetch_release_durations(cfg.fetch_release_durations);
        provider = provider.with_resolve_original_recordings(cfg.resolve_original_recordings);
        if let Some(store) = &listings {
            provider = provider.with_listings(Arc::clone(store));
        }
        providers.push(Arc::new(provider));
    }

    if let Some(cfg) = &config.discogs {
        let token = cfg.user_token.as_ref().and_then(|c| c.resolve());
        let base_url = cfg.base_url.as_ref().and_then(|c| c.resolve());
        let mut provider =
            discogs::Provider::new_with_client_and_base_url(Arc::clone(&http), token, base_url)?;
        if let Some(store) = &listings {
            provider = provider.with_listings(Arc::clone(store));
        }
        providers.push(Arc::new(provider));
    }

    if let Some(cfg) = &config.soundcloud {
        match cfg.server_url.resolve() {
            None => skip_missing("soundcloud", "server_url not set"),
            Some(url) => {
                providers.push(Arc::new(soundcloud::Provider::new(Arc::clone(&http), url)))
            }
        }
    }

    if let Some(cfg) = &config.nicovideo {
        match cfg.server_url.resolve() {
            None => skip_missing("nicovideo", "server_url not set"),
            Some(url) => providers.push(Arc::new(nicovideo::Provider::new(Arc::clone(&http), url))),
        }
    }

    if let Some(cfg) = &config.vocadb {
        let path = cfg.db_path();
        if path.exists() {
            match vocadb::Mirror::open(&path) {
                Ok(mirror) => providers.push(Arc::new(
                    vocadb::Provider::new(Arc::new(mirror))
                        .with_resolve_originals(cfg.resolve_original_recordings),
                )),
                Err(e) => warn!("[registry] skipping vocadb: could not open {path:?}: {e}"),
            }
        } else {
            debug!("[registry] skipping vocadb: no local copy at {path:?}");
        }
    }

    if let Some(cfg) = &config.anisongdb {
        let path = cfg.db_path();
        if path.exists() {
            match anisongdb::Mirror::open(&path) {
                Ok(mirror) => providers.push(Arc::new(anisongdb::Provider::new(Arc::new(mirror)))),
                Err(e) => warn!("[registry] skipping anisongdb: could not open {path:?}: {e}"),
            }
        } else {
            debug!("[registry] skipping anisongdb: no local copy at {path:?}");
        }
    }

    if let Some(cfg) = &config.local {
        let base_dir = cfg.base_dir.clone().map(Ok).unwrap_or_else(|| {
            std::env::current_dir().map_err(|e| Error::InvalidCredentials(e.to_string()))
        })?;
        providers.push(Arc::new(local::Provider::new(base_dir)));
    }

    Ok(providers)
}

// ── HTTP coalesce rules ───────────────────────────────────────────────────────

/// Coalesce rules contributed by all backends. Pass this into
/// `HttpClientConfig::coalescer_rules` before calling `build()` to enable
/// batched upstream calls for endpoints that support it.
pub fn coalesce_rules() -> Vec<Arc<dyn crate::http::CoalesceRule>> {
    vec![
        youtube_api::YouTubeListRule::videos(),
        youtube_api::YouTubeListRule::channels(),
        youtube_api::YouTubeListRule::playlists(),
        spotify::SpotifyBatchRule::tracks(),
        spotify::SpotifyBatchRule::albums(),
        spotify::SpotifyBatchRule::artists(),
    ]
}

// ── URL canonicalization ──────────────────────────────────────────────────────

/// Return one `CanonicalizeProvider` per backend, in match-priority order.
/// These are zero-cost unit structs — no credentials required.
pub fn all_canonicalize_providers() -> Vec<Arc<dyn CanonicalizeProvider>> {
    vec![
        Arc::new(youtube_api::canonicalize::Canonicalizer),
        Arc::new(spotify::canonicalize::Canonicalizer),
        Arc::new(soundcloud::canonicalize::Canonicalizer),
        Arc::new(nicovideo::canonicalize::Canonicalizer),
        Arc::new(discogs::canonicalize::Canonicalizer),
        Arc::new(musicbrainz::canonicalize::Canonicalizer),
        Arc::new(vocadb::canonicalize::Canonicalizer),
        Arc::new(anisongdb::Canonicalizer),
    ]
}

/// Run `raw` through every backend canonicalizer; return the first hit.
pub fn canonicalize(raw: &str) -> Option<CanonicalizeResult> {
    let k = StandardProviderKeys::UNKNOWN_URL;
    youtube_api::canonicalize::canonicalize(k, raw)
        .or_else(|| spotify::canonicalize::canonicalize(k, raw))
        .or_else(|| soundcloud::canonicalize::canonicalize(k, raw))
        .or_else(|| nicovideo::canonicalize::canonicalize(k, raw))
        .or_else(|| discogs::canonicalize::canonicalize(k, raw))
        .or_else(|| musicbrainz::canonicalize::canonicalize(k, raw))
        .or_else(|| vocadb::canonicalize::canonicalize(k, raw))
        .or_else(|| anisongdb::canonicalize(k, raw))
}

/// Canonicalize a URL to its lookup key. Falls back to the raw input when no
/// backend recognizes the shape.
pub fn normalize(raw: &str) -> String {
    canonicalize(raw)
        .map(|r| r.canonical_identifier)
        .unwrap_or_else(|| raw.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_null_disables_backend() {
        let config: RegistryConfig = serde_yaml_ng::from_str("youtube_api: ~").unwrap();
        assert!(config.youtube_api.is_none());
        assert!(config.spotify.is_some());
    }

    #[test]
    fn test_empty_config_enables_all() {
        let config: RegistryConfig = serde_yaml_ng::from_str("{}").unwrap();
        assert!(config.youtube_api.is_some());
        assert!(config.spotify.is_some());
        assert!(config.musicbrainz.is_some());
        assert!(config.discogs.is_some());
        assert!(config.soundcloud.is_some());
        assert!(config.nicovideo.is_some());
        assert!(config.local.is_some());
        assert!(config.vocadb.is_some());
        assert!(config.anisongdb.is_some());
    }

    #[test]
    fn test_literal_credential() {
        let config: RegistryConfig =
            serde_yaml_ng::from_str("youtube_api:\n  api_key: my-literal-key").unwrap();
        let cfg = config.youtube_api.unwrap();
        assert_eq!(cfg.api_key.resolve(), Some("my-literal-key".into()));
    }

    #[test]
    fn test_env_credential() {
        let config: RegistryConfig =
            serde_yaml_ng::from_str("youtube_api:\n  api_key: { env: PATH }").unwrap();
        let cfg = config.youtube_api.unwrap();
        assert!(cfg.api_key.resolve().is_some()); // PATH is always set
    }

    #[test]
    fn youtube_video_variants_collapse() {
        let canonical = "https://youtu.be/dQw4w9WgXcQ";
        assert_eq!(normalize("https://youtu.be/dQw4w9WgXcQ"), canonical);
        assert_eq!(
            normalize("https://www.youtube.com/watch?v=dQw4w9WgXcQ"),
            canonical
        );
        assert_eq!(
            normalize("https://m.youtube.com/watch?v=dQw4w9WgXcQ"),
            canonical
        );
        assert_eq!(
            normalize("https://music.youtube.com/watch?v=dQw4w9WgXcQ"),
            canonical
        );
        assert_eq!(
            normalize("https://www.youtube.com/shorts/dQw4w9WgXcQ"),
            canonical
        );
        assert_eq!(
            normalize("https://www.youtube.com/embed/dQw4w9WgXcQ"),
            canonical
        );
        assert_eq!(
            normalize("https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=42s&feature=share"),
            canonical
        );
    }

    #[test]
    fn spotify_track_canonical() {
        let id = "4uLU6hMCjMI75M1A2tKUQC";
        let canonical = format!("https://open.spotify.com/track/{id}");
        assert_eq!(
            normalize(&format!("https://open.spotify.com/track/{id}?si=abc")),
            canonical
        );
    }

    #[test]
    fn unknown_url_passes_through() {
        let url = "https://example.com/some/page";
        assert_eq!(normalize(url), url);
    }

    #[test]
    fn youtu_be_with_query_canonicalizes() {
        assert_eq!(
            normalize("https://youtu.be/dQw4w9WgXcQ?si=abc&t=42"),
            "https://youtu.be/dQw4w9WgXcQ"
        );
    }

    #[test]
    fn spotify_intl_prefix_canonicalizes() {
        let id = "4uLU6hMCjMI75M1A2tKUQC";
        let canonical = format!("https://open.spotify.com/track/{id}");
        assert_eq!(
            normalize(&format!(
                "https://open.spotify.com/intl-de/track/{id}?si=abc"
            )),
            canonical
        );
        assert_eq!(
            normalize(&format!("https://open.spotify.com/intl-pt-br/track/{id}")),
            canonical
        );
    }

    #[test]
    fn normalize_idempotent() {
        for raw in [
            "https://youtu.be/dQw4w9WgXcQ",
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            "https://example.com/foo",
        ] {
            let once = normalize(raw);
            let twice = normalize(&once);
            assert_eq!(once, twice, "not idempotent for {raw:?}");
        }
    }
}
