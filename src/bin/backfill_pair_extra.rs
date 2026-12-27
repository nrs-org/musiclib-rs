//! One-shot backfill of facts in `entry_source.track_extra` that importers
//! only started storing later. It re-fetches the pairs imported before that
//! and writes the one field.
//!
//! - `topic-credits`: the credits in YouTube's auto-generated videos, those on
//!   "- Topic" channels (`youtube_api/topic.rs`). 50 cost one quota unit.
//! - `members`: who is in a group (`musicbrainz/artist.rs`), for every
//!   MusicBrainz artist. Best run against a local mirror.
//!
//! Backs the DB up with `VACUUM INTO` first. `--dry-run` reports without
//! writing.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::Context as _;
use clap::{Parser, ValueEnum};
use futures::StreamExt as _;
use musiclib_rs::{
    app_dirs,
    http::HttpClientConfig,
    providers::{
        FetchProvider,
        registry::{RegistryConfig, build_providers},
        types::{EntryFetchOptionsPool, EntrySpecificData},
    },
};
use rusqlite::{Connection, params};
use serde_json::json;
use tracing::{info, warn};

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Fact {
    TopicCredits,
    Members,
}

impl Fact {
    fn source(self) -> &'static str {
        match self {
            Fact::TopicCredits => "youtube",
            Fact::Members => "musicbrainz",
        }
    }

    /// Its key in `track_extra`.
    fn key(self) -> &'static str {
        match self {
            Fact::TopicCredits => "credits",
            Fact::Members => "members",
        }
    }

    /// The identifiers that may be missing it. `?1` is the source.
    fn pairs(self) -> &'static str {
        match self {
            Fact::TopicCredits => {
                "SELECT DISTINCT v.identifier FROM contribution c \
                 JOIN entry_source v ON v.source = c.source AND v.identifier = c.identifier \
                 WHERE c.source = ?1 AND c.role = 'uploader' AND c.artist_source = ?1 \
                   AND v.fetched_at IS NOT NULL AND v.gone_at IS NULL \
                   AND json_extract(v.track_extra, '$.credits') IS NULL \
                   AND EXISTS (SELECT 1 FROM entry_alias a WHERE a.source = ?1 \
                     AND a.identifier = c.artist_identifier AND a.name LIKE '% - Topic')"
            }
            // Stubs too: most groups are only ever seen in a credit.
            Fact::Members => {
                "SELECT s.identifier FROM entry_source s JOIN entry e ON e.id = s.entry_id \
                 WHERE s.source = ?1 AND e.entry_type = 'artist' AND s.gone_at IS NULL \
                   AND json_extract(s.track_extra, '$.members') IS NULL"
            }
        }
    }

    /// What a fetch says, as stored; `None` for nothing.
    fn of(self, data: EntrySpecificData) -> anyhow::Result<Option<serde_json::Value>> {
        let found = match (self, data) {
            (Fact::TopicCredits, EntrySpecificData::Track { credits, .. }) => json!(credits),
            (Fact::Members, EntrySpecificData::Artist { members }) => json!(members),
            _ => anyhow::bail!("not the expected kind of entry"),
        };
        Ok(found
            .as_array()
            .is_some_and(|a| !a.is_empty())
            .then_some(found))
    }
}

#[derive(Parser, Debug)]
#[command(
    version,
    about = "Store a fact importers didn't use to, for pairs already imported"
)]
struct Args {
    fact: Fact,
    /// Music library database. Defaults to <data_dir>/musiclib.db.
    #[arg(long)]
    db: Option<PathBuf>,
    /// Provider credentials config. Defaults to <config_dir>/providers.yaml.
    #[arg(long)]
    registry_config: Option<PathBuf>,
    /// HTTP client config. Defaults to <config_dir>/http.yaml.
    #[arg(long)]
    http_config: Option<PathBuf>,
    /// Report what would change, write nothing.
    #[arg(long)]
    dry_run: bool,
    /// Concurrent video fetches; requests are only batched when concurrent.
    #[arg(long, default_value_t = 200)]
    concurrency: usize,
    #[command(flatten)]
    dirs: app_dirs::DirArgs,
}

async fn load_config<T: Default + serde::de::DeserializeOwned>(
    explicit: Option<PathBuf>,
    default: &Path,
) -> anyhow::Result<T> {
    let path = match explicit {
        Some(p) => p,
        None if default.exists() => default.to_owned(),
        None => return Ok(T::default()),
    };
    let text = tokio::fs::read_to_string(&path)
        .await
        .with_context(|| format!("reading {}", path.display()))?;
    Ok(serde_yaml_ng::from_str(&text)?)
}

async fn fetch(
    provider: Arc<dyn FetchProvider>,
    fact: Fact,
    url: &str,
) -> anyhow::Result<Option<serde_json::Value>> {
    let pool = Arc::new(EntryFetchOptionsPool::default());
    let result = provider
        .fetch_entry(fact.source(), url, pool, EntryFetchOptionsPool::DEFAULT_ID)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    fact.of(result.specific_data)
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let res = run().await;
    // Responses still queued for the HTTP cache would be lost on exit.
    musiclib_rs::httpcache::db::flush_all().await;
    res
}

async fn run() -> anyhow::Result<()> {
    dotenv::dotenv().ok();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
                tracing_subscriber::EnvFilter::new("warn,backfill_pair_extra=info")
            }),
        )
        .init();

    let args = Args::parse();
    let fact = args.fact;
    args.dirs.apply();
    let config_dir = app_dirs::config_dir();
    let registry_config: RegistryConfig =
        load_config(args.registry_config, &config_dir.join("providers.yaml")).await?;
    let mut http_config: HttpClientConfig =
        load_config(args.http_config, &config_dir.join("http.yaml")).await?;
    http_config.coalescer_rules = musiclib_rs::providers::registry::coalesce_rules();
    let providers = build_providers(&registry_config, http_config.build().await?)?;

    let db_path = args
        .db
        .unwrap_or_else(|| app_dirs::data_dir().join("musiclib.db"));
    let mut conn = Connection::open_with_flags(
        &db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(std::time::Duration::from_secs(60))?;
    let urls: Vec<String> = conn
        .prepare(fact.pairs())?
        .query_map(params![fact.source()], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let Some(sample) = urls.first() else {
        info!("Nothing left without it");
        return Ok(());
    };
    let mut provider = None;
    for p in &providers {
        if p.canonicalize(fact.source(), sample).await.is_some() {
            provider = Some(Arc::clone(p));
            break;
        }
    }
    let provider = provider.with_context(|| format!("no {} provider", fact.source()))?;

    info!("Re-fetching {} {} pair(s)", urls.len(), fact.source());
    let results = musiclib_rs::http::Activity::global()
        .track(
            futures::stream::iter(urls.into_iter().map(|url| {
                let provider = Arc::clone(&provider);
                async move {
                    let result = fetch(provider, fact, &url).await;
                    (url, result)
                }
            }))
            .buffer_unordered(args.concurrency.max(1))
            .collect::<Vec<_>>(),
        )
        .await;

    let (mut found, mut without, mut failed) = (Vec::new(), 0, 0);
    for (url, result) in results {
        match result {
            Ok(None) => without += 1,
            Ok(Some(value)) => found.push((url, value)),
            Err(e) => {
                failed += 1;
                warn!("Skipping {url}: {e}");
            }
        }
    }
    let items: usize = found
        .iter()
        .filter_map(|(_, value)| value.as_array().map(Vec::len))
        .sum();
    info!(
        "{}{} pair(s) with {items} {}, {without} without any, {failed} failed",
        if args.dry_run { "[dry run] " } else { "" },
        found.len(),
        fact.key(),
    );
    if args.dry_run || found.is_empty() {
        return Ok(());
    }

    let backup = db_path.with_extension(format!(
        "db.pre-{}-{}",
        fact.key(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs()
    ));
    info!("Backing up to {}", backup.display());
    conn.execute("VACUUM INTO ?1", params![backup.display().to_string()])?;
    let path = format!("$.{}", fact.key());
    let tx = conn.transaction()?;
    for (url, value) in &found {
        tx.prepare_cached(
            "UPDATE entry_source \
             SET track_extra = json_set(COALESCE(track_extra, '{}'), ?1, json(?2)) \
             WHERE source = ?3 AND identifier = ?4",
        )?
        .execute(params![path, value.to_string(), fact.source(), url])?;
    }
    tx.commit()?;
    Ok(())
}
